//! Scrolling: user-initiated (interactive) and programmatic scrolling of nodes and the
//! viewport, and the scroll animations (smooth scrolls and flings) which drive them.

use std::time::Duration;

use blitz_traits::events::{BlitzScrollEvent, DomEvent, DomEventData, EventDispatchSource};
use blitz_traits::node_id::NodeId;
use blitz_traits::time::Timestamp;
use style::properties::ComputedValues;
use style::properties::generated::longhands::position::computed_value::T as Position;
use style::values::computed::Overflow;
use style::values::computed::length::{CSSPixelLength, NonNegativeLengthPercentageOrAuto};
use style::values::specified::box_::DisplayInside;
use stylo_taffy::CopyStyleGetters;

use crate::events::DragMode;
use crate::util::Point;
use crate::{BaseDocument, Node};

fn node_scroll_range(node: &Node, include_hidden: bool) -> (Point<f64>, Point<f64>) {
    let scrollable = |overflow| match overflow {
        Overflow::Scroll | Overflow::Auto => true,
        Overflow::Hidden => include_hidden,
        _ => false,
    };
    let (overflow_x, overflow_y) = node
        .primary_styles()
        .map(|styles| (styles.clone_overflow_x(), styles.clone_overflow_y()))
        .unwrap_or((Overflow::Visible, Overflow::Visible));
    let can_x_scroll = scrollable(overflow_x);
    let can_y_scroll = scrollable(overflow_y);
    let current = *node.scroll_offset();
    let (min, max) = node.scroll_range();
    let (min_x, max_x) = if can_x_scroll {
        (min.x, max.x)
    } else if !include_hidden && overflow_x == Overflow::Hidden {
        (current.x, current.x)
    } else {
        (0.0, 0.0)
    };
    let (min_y, max_y) = if can_y_scroll {
        (min.y, max.y)
    } else if !include_hidden && overflow_y == Overflow::Hidden {
        (current.y, current.y)
    } else {
        (0.0, 0.0)
    };
    (Point { x: min_x, y: min_y }, Point { x: max_x, y: max_y })
}

fn viewport_axis_scrollable(overflow: Overflow, include_hidden: bool) -> bool {
    match overflow {
        Overflow::Visible | Overflow::Auto | Overflow::Scroll => true,
        Overflow::Hidden | Overflow::Clip => include_hidden,
    }
}

fn can_scroll_axis(current: f64, min: f64, max: f64, delta: f64) -> bool {
    (delta < 0.0 && current > min) || (delta > 0.0 && current < max)
}

fn resolve_scroll_padding_side(val: &NonNegativeLengthPercentageOrAuto, basis: f64) -> f64 {
    let basis = if basis.is_finite() && basis > 0.0 {
        basis
    } else {
        0.0
    };
    match val {
        NonNegativeLengthPercentageOrAuto::Auto => 0.0,
        NonNegativeLengthPercentageOrAuto::LengthPercentage(lp) => {
            let px = lp.0.resolve(CSSPixelLength::new(basis as f32)).px();
            if px.is_finite() {
                px.max(0.0) as f64
            } else {
                0.0
            }
        }
    }
}

fn resolve_scroll_padding_sides(
    styles: &ComputedValues,
    scrollport_width: f64,
    scrollport_height: f64,
) -> (f64, f64, f64, f64) {
    let padding = styles.get_padding();
    (
        resolve_scroll_padding_side(&padding.scroll_padding_top, scrollport_height),
        resolve_scroll_padding_side(&padding.scroll_padding_right, scrollport_width),
        resolve_scroll_padding_side(&padding.scroll_padding_bottom, scrollport_height),
        resolve_scroll_padding_side(&padding.scroll_padding_left, scrollport_width),
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScrollBehavior {
    #[default]
    Auto,
    Instant,
    Smooth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollLogicalPosition {
    Start,
    Center,
    End,
    Nearest,
}

/// What a scroll applies to.
///
/// Per the CSS overflow propagation rules the root element has no scrolling mechanism of its
/// own (its overflow is applied to the viewport), so [`ScrollTarget::Node`] holding the root
/// element is equivalent to [`ScrollTarget::Viewport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollTarget {
    Node(NodeId),
    Viewport,
}

/// How far to scroll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScrollAmount {
    /// An absolute scroll offset.
    To(Point<f64>),
    /// A delta to apply to the current scroll offset.
    By(Point<f64>),
}

/// What to do with scroll which the target cannot consume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollOverflow {
    /// Discard it: the scroll affects exactly one scroller.
    Clamp,
    /// Transfer it to the next scroller in the scroll chain (the parent node, and eventually
    /// the viewport).
    Chain,
}

/// Who initiated a scroll. Determines which overflow values count as scrollable:
/// `overflow: hidden` boxes have a scrolling box which programmatic scrolls apply to,
/// but no user scrolling mechanism.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollSource {
    /// A user-initiated scroll (wheel, touch, scrollbar drag, keyboard).
    User,
    /// A script-initiated scroll (`scrollTo` and friends, fragment navigation).
    Programmatic,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScrollRequest {
    pub(crate) target: ScrollTarget,
    pub(crate) amount: ScrollAmount,
    pub(crate) overflow: ScrollOverflow,
    pub(crate) source: ScrollSource,
    pub(crate) behavior: ScrollBehavior,
    /// Whether to abort a smooth scroll in progress. Set for user-initiated scrolls, so that
    /// an animation does not fight the user's input for the rest of its duration.
    pub(crate) interrupt_animation: bool,
    /// Timestamp for any `scroll` event produced by this scroll (the causing UI event's
    /// timestamp for input-driven scrolls, or `frame_time()` for programmatic/embedder scrolls).
    pub(crate) timestamp: Timestamp,
}

/// State driving a fling: the scroll which continues, decelerating, after a touch pan
/// is released with some velocity.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FlingState {
    pub(crate) target: NodeId,
    /// The time the fling was last advanced to: the release time of the pan which started
    /// it, then the time of each frame which has integrated it.
    pub(crate) last_seen_time: Timestamp,
    /// Velocity in CSS pixels per millisecond.
    pub(crate) x_velocity: f64,
    pub(crate) y_velocity: f64,
}

/// State driving a smooth (animated) scroll towards a target offset. Used for
/// fragment navigation (`#anchor` links) and programmatic smooth scrolling.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ScrollToState {
    /// What is being scrolled.
    pub(crate) target: ScrollTarget,
    /// The scroll offset at the start of the animation.
    pub(crate) start: Point<f64>,
    /// The scroll offset to animate towards.
    pub(crate) end: Point<f64>,
    /// The frame time at which the animation started, or `None` until the first resolve
    /// that samples it.
    pub(crate) start_time: Option<Timestamp>,
    /// Total duration of the animation.
    pub(crate) duration: Duration,
}

impl ScrollToState {
    fn progress(&self, now: Timestamp) -> f64 {
        let Some(start_time) = self.start_time else {
            return 0.0;
        };
        ((now - start_time).as_secs_f64() / self.duration.as_secs_f64()).min(1.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ScrollAnimationState {
    None,
    Fling(FlingState),
    /// A smooth scroll of the viewport towards a target offset.
    ScrollTo(ScrollToState),
}

/// Cubic ease-in-out easing function, mapping a normalised time `t` in `[0, 1]`
/// to an eased progress value in `[0, 1]`. Used to give smooth scrolls a natural
/// acceleration/deceleration curve.
fn ease_in_out_cubic(t: f64) -> f64 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let f = 2.0 * t - 2.0;
        1.0 + (f * f * f) / 2.0
    }
}

impl BaseDocument {
    pub(crate) fn clamp_node_scroll_offset(&mut self, node_id: NodeId) {
        let node = &self.nodes[node_id];
        if !node.is_element()
            || *node.scroll_offset() == Point::ZERO
            || self
                .try_root_element()
                .is_some_and(|root| root.id == node_id)
        {
            return;
        }
        let (min, max) = node_scroll_range(node, true);
        let current = *node.scroll_offset();
        let clamped = Point {
            x: current.x.clamp(min.x, max.x),
            y: current.y.clamp(min.y, max.y),
        };
        if clamped != current {
            *self.nodes[node_id].scroll_offset_mut() = clamped;
            self.nodes.bump_geometry_generation();
            self.mark_accessibility_scrolled(node_id);
            self.queue_scroll_event(ScrollTarget::Node(node_id), self.frame_time());
        }
    }

    pub(crate) fn reset_node_scroll_state(&mut self, node_id: NodeId) {
        if let Some(layout) = self.nodes[node_id].try_layout_data_mut()
            && layout.scroll_offset != Point::ZERO
        {
            layout.scroll_offset = Point::ZERO;
            self.nodes.bump_geometry_generation();
            self.mark_accessibility_scrolled(node_id);
        }
        if let ScrollAnimationState::ScrollTo(state) = &self.scroll_animation
            && state.target == ScrollTarget::Node(node_id)
        {
            self.scroll_animation = ScrollAnimationState::None;
        }
    }

    pub(crate) fn clamp_viewport_scroll(&mut self) {
        let (current, min, max) = self.scroll_state(ScrollTarget::Viewport, true);
        let clamped = Point {
            x: current.x.clamp(min.x, max.x),
            y: current.y.clamp(min.y, max.y),
        };
        if clamped != current {
            self.set_viewport_scroll(clamped);
            self.queue_scroll_event(ScrollTarget::Viewport, self.frame_time());
        }
    }

    pub(crate) fn clamp_scroll_animation(&mut self) {
        if let ScrollAnimationState::ScrollTo(state) = &self.scroll_animation {
            let state = state.clone();
            let (current, min, max) = self.scroll_state(state.target, true);
            let end = Point {
                x: state.end.x.clamp(min.x, max.x),
                y: state.end.y.clamp(min.y, max.y),
            };
            if current == end || state.start == end {
                self.scroll_animation = ScrollAnimationState::None;
            } else if end != state.end {
                let eased = ease_in_out_cubic(state.progress(self.frame_time()));
                if eased >= 1.0 {
                    self.scroll_animation = ScrollAnimationState::None;
                } else if let ScrollAnimationState::ScrollTo(state) = &mut self.scroll_animation {
                    state.start = Point {
                        x: (current.x - end.x * eased) / (1.0 - eased),
                        y: (current.y - end.y * eased) / (1.0 - eased),
                    };
                    state.end = end;
                }
            }
        }
    }

    /// Apply a scroll to the document, returning whether anything moved.
    ///
    /// This is the single scrolling primitive: user-initiated scrolls
    /// ([`BaseDocument::scroll_chain_by`]) and programmatic scrolls
    /// ([`BaseDocument::scroll_to`]) differ only in the [`ScrollRequest`] they build.
    pub(crate) fn scroll(&mut self, request: ScrollRequest) -> bool {
        if request.interrupt_animation
            && matches!(self.scroll_animation, ScrollAnimationState::ScrollTo(_))
        {
            self.scroll_animation = ScrollAnimationState::None;
        }

        let target = self.canonical_scroll_target(request.target);

        // Text inputs and sub-documents scroll their own content rather than an overflow
        // scrollport, so they only take part in the user-initiated path.
        if let (ScrollTarget::Node(node_id), ScrollAmount::By(delta), ScrollSource::User) =
            (target, request.amount, request.source)
        {
            if let Some(has_changed) = self.scroll_inner_content_by(node_id, delta, request) {
                return has_changed;
            }
        }

        let include_hidden = request.source == ScrollSource::Programmatic;
        let (current, min, max) = self.scroll_state(target, include_hidden);
        let unclamped = match request.amount {
            ScrollAmount::To(to) => to,
            ScrollAmount::By(by) => Point {
                x: current.x + by.x,
                y: current.y + by.y,
            },
        };
        let end = Point {
            x: unclamped.x.clamp(min.x, max.x),
            y: unclamped.y.clamp(min.y, max.y),
        };

        if self.should_scroll_smoothly(target, request.behavior) {
            self.start_scroll_animation(target, end);
            return end != current;
        }

        let has_changed = self.write_scroll_offset(target, end, request.timestamp);
        if has_changed {
            self.track_scroll(target);
        }

        // Transfer the delta the target could not consume to the next scroller in the chain.
        if request.overflow == ScrollOverflow::Chain {
            let contains = self.contains_scroll(target);
            let remainder = Point {
                x: if contains.x { 0.0 } else { unclamped.x - end.x },
                y: if contains.y { 0.0 } else { unclamped.y - end.y },
            };
            if remainder != Point::ZERO {
                if let Some(next) = self.next_scroller_in_chain(target) {
                    let request = ScrollRequest {
                        target: next,
                        amount: ScrollAmount::By(remainder),
                        ..request
                    };
                    return has_changed | self.scroll(request);
                }
            }
        }

        has_changed
    }

    /// Scroll a node which scrolls content of its own rather than an overflow scrollport
    /// (a text input or a sub-document), returning `None` if the node is not such a node.
    fn scroll_inner_content_by(
        &mut self,
        node_id: NodeId,
        delta: Point<f64>,
        request: ScrollRequest,
    ) -> Option<bool> {
        let node = self.nodes.get_mut(node_id)?;

        if let Some(mut sub_doc) = node.subdoc_mut().map(|doc| doc.inner_mut()) {
            let target = sub_doc
                .get_hover_node_id()
                .map_or(ScrollTarget::Viewport, ScrollTarget::Node);
            // TODO: propagate the remaining scroll to the outer document
            let request = ScrollRequest {
                target,
                amount: ScrollAmount::By(delta),
                overflow: ScrollOverflow::Chain,
                ..request
            };
            return Some(sub_doc.scroll(request));
        }

        // Single-line inputs scroll their text horizontally, multi-line inputs vertically.
        node.element_data()?.text_input_data()?;
        let content_box_width = node.final_layout().content_box_width();
        let content_box_height = node.final_layout().content_box_height();
        let input = node
            .element_data_mut()
            .and_then(|el| el.text_input_data_mut())
            .unwrap();

        // `TextInputData::scroll_by` takes (and returns the unconsumed part of) a delta in
        // the opposite direction to a scroll offset.
        let mut remainder = delta;
        if input.is_multiline {
            remainder.y =
                -(input.scroll_by(-delta.y as f32, content_box_width, content_box_height) as f64);
        } else {
            remainder.x =
                -(input.scroll_by(-delta.x as f32, content_box_width, content_box_height) as f64);
        }

        let has_changed = remainder != delta;

        if request.overflow == ScrollOverflow::Chain {
            // Text inputs scroll their own content, so they need no scroll container check.
            let contains = self.nodes[node_id].contains_overscroll();
            if contains.x {
                remainder.x = 0.0;
            }
            if contains.y {
                remainder.y = 0.0;
            }

            if remainder != Point::ZERO {
                if let Some(next) = self.next_scroller_in_chain(ScrollTarget::Node(node_id)) {
                    let request = ScrollRequest {
                        target: next,
                        amount: ScrollAmount::By(remainder),
                        ..request
                    };
                    return Some(has_changed | self.scroll(request));
                }
            }
        }

        Some(has_changed)
    }

    /// Whether `overscroll-behavior` stops scroll chaining out of `target` on the x and y axes.
    /// The property applies to scroll containers only.
    fn contains_scroll(&self, target: ScrollTarget) -> Point<bool> {
        let ScrollTarget::Node(node_id) = target else {
            return Point { x: false, y: false };
        };
        self.nodes
            .get(node_id)
            .filter(|node| node.is_scroll_container())
            .map_or(Point { x: false, y: false }, Node::contains_overscroll)
    }

    /// The scroller which unconsumed scroll is transferred to: the node's containing block,
    /// or the viewport once the chain reaches the root element or runs out of nodes.
    fn next_scroller_in_chain(&self, target: ScrollTarget) -> Option<ScrollTarget> {
        match target {
            ScrollTarget::Viewport => None,
            ScrollTarget::Node(node_id) => {
                let root_id = self.try_root_element().map(|root| root.id);
                let doc_root_id = self.root_node().id;
                let next = self
                    .nodes
                    .get(node_id)
                    .and_then(|node| node.containing_block().or(node.parent))
                    .filter(|&cb_id| Some(cb_id) != root_id && cb_id != doc_root_id)
                    .map_or(ScrollTarget::Viewport, ScrollTarget::Node);
                Some(next)
            }
        }
    }

    /// Resolve a scroll target to the scroller which actually moves: the root element scrolls
    /// the viewport, per the CSS overflow propagation rules.
    fn canonical_scroll_target(&self, target: ScrollTarget) -> ScrollTarget {
        match target {
            ScrollTarget::Node(node_id)
                if self.try_root_element().is_some_and(|el| el.id == node_id) =>
            {
                ScrollTarget::Viewport
            }
            target => target,
        }
    }

    /// Write a scroll target's offset (which must already be clamped to its scrollable
    /// range), dispatching a `scroll` event and returning whether the offset changed.
    fn write_scroll_offset(
        &mut self,
        target: ScrollTarget,
        offset: Point<f64>,
        timestamp: Timestamp,
    ) -> bool {
        match self.canonical_scroll_target(target) {
            ScrollTarget::Viewport => {
                let initial = self.viewport_scroll();
                self.set_viewport_scroll(offset);
                if offset == initial {
                    return false;
                }

                self.queue_scroll_event(ScrollTarget::Viewport, timestamp);

                self.shell_provider.request_redraw();
                true
            }
            ScrollTarget::Node(node_id) => {
                let Some(node) = self.nodes.get_mut(node_id) else {
                    return false;
                };

                let initial = *node.scroll_offset();
                *node.scroll_offset_mut() = offset;
                if offset == initial {
                    return false;
                }

                self.nodes.bump_geometry_generation();
                self.mark_accessibility_scrolled(node_id);
                self.queue_scroll_event(ScrollTarget::Node(node_id), timestamp);

                self.show_scrollbars(node_id);
                self.shell_provider.request_redraw();
                true
            }
        }
    }

    fn queue_scroll_event(&mut self, target: ScrollTarget, timestamp: Timestamp) {
        match target {
            ScrollTarget::Viewport => {
                if let Some(root_id) = self.try_root_element().map(|root| root.id)
                    && let Some(event) = self.viewport_scroll_event_data()
                {
                    self.queue_ua_event(root_id, DomEventData::Scroll(event), timestamp);
                }
            }
            ScrollTarget::Node(node_id) => {
                let event = self.nodes[node_id].scroll_event_data();
                self.queue_ua_event(node_id, DomEventData::Scroll(event), timestamp);
            }
        }
    }

    /// The data of a `scroll` or `scrollend` event for the viewport
    pub(crate) fn viewport_scroll_event_data(&self) -> Option<BlitzScrollEvent> {
        let root = self.try_root_element()?;
        let offset = self.viewport_scroll();
        let layout = *root.final_layout();
        let scale = self.viewport.scale() as f64;
        Some(BlitzScrollEvent {
            scroll_top: offset.y,
            scroll_left: offset.x,
            scroll_width: layout.size.width.max(root.scroll_width()) as i32,
            scroll_height: layout.size.height.max(root.scroll_height()) as i32,
            client_width: (self.viewport.window_size.0 as f64 / scale) as i32,
            client_height: (self.viewport.window_size.1 as f64 / scale) as i32,
        })
    }

    /// Whether a user scroll gesture may still move scrollers: a touch pan or scrollbar
    /// drag is under way, or a wheel gesture has not ended (including one waiting out its
    /// end delay).
    fn scroll_gesture_in_progress(&self) -> bool {
        matches!(
            self.drag_mode,
            DragMode::Panning(_) | DragMode::ScrollbarDrag(_)
        ) || !self.wheel_gesture.is_idle()
    }

    /// When the document next needs a frame resolved, if no further input arrives first.
    /// Currently this is when a wheel gesture with no end event is taken to have ended. The
    /// embedder should schedule a frame for then, checking this after handling input and
    /// after each resolve.
    pub fn needs_wakeup_at(&self) -> Option<Timestamp> {
        self.wheel_gesture.ends_at()
    }

    /// Record that a scroller moved, so that it gets a `scrollend` event once it settles
    fn track_scroll(&mut self, target: ScrollTarget) {
        let target = self.canonical_scroll_target(target);
        if !self.active_scroll_nodes.contains(&target) {
            self.active_scroll_nodes.push(target);
        }
    }

    /// Queue a `scrollend` event for each scroller which moved and which no scroll
    /// animation is still moving.
    pub(crate) fn queue_scrollend_events(&mut self) {
        if self.active_scroll_nodes.is_empty() || self.scroll_gesture_in_progress() {
            return;
        }
        let animating = match &self.scroll_animation {
            ScrollAnimationState::Fling(_) => return,
            ScrollAnimationState::ScrollTo(state) => {
                Some(self.canonical_scroll_target(state.target))
            }
            ScrollAnimationState::None => None,
        };
        // Taken and put back to reuse the allocation
        let mut active = std::mem::take(&mut self.active_scroll_nodes);
        active.retain(|&target| {
            if Some(target) == animating {
                return true;
            }
            self.queue_scrollend_event(target);
            false
        });
        self.active_scroll_nodes = active;
    }

    fn queue_scrollend_event(&mut self, target: ScrollTarget) {
        // Scrollers removed since they moved are pruned here, rather than on removal
        let event_target = match target {
            ScrollTarget::Viewport => self.root_node().id,
            ScrollTarget::Node(node_id) => match self.nodes.get(node_id) {
                Some(node) if node.is_element() && node.flags.is_in_document() => node_id,
                _ => return,
            },
        };
        let data = match target {
            ScrollTarget::Viewport => match self.viewport_scroll_event_data() {
                Some(data) => data,
                None => return,
            },
            ScrollTarget::Node(node_id) => self.nodes[node_id].scroll_event_data(),
        };
        let mut event = DomEvent::new(
            event_target,
            DomEventData::ScrollEnd(data),
            EventDispatchSource::UserAgent,
            self.frame_time(),
        );
        // A viewport `scrollend` targets the document and bubbles to the window
        event.bubbles = target == ScrollTarget::Viewport;
        self.queue_event(event);
    }

    pub fn scroll_node_by(&mut self, node_id: NodeId, x: f64, y: f64) {
        self.scroll_node_by_has_changed(node_id, x, y);
    }

    /// Scroll a node by given x and y
    /// Will bubble scrolling up to parent node once it can no longer scroll further
    /// If we're already at the root node, bubbles scrolling up to the viewport
    pub fn scroll_node_by_has_changed(&mut self, node_id: NodeId, x: f64, y: f64) -> bool {
        self.scroll(ScrollRequest {
            target: ScrollTarget::Node(node_id),
            // A user-facing scroll delta moves the content, i.e. the opposite direction
            // to the scroll offset.
            amount: ScrollAmount::By(Point { x: -x, y: -y }),
            overflow: ScrollOverflow::Chain,
            source: ScrollSource::User,
            behavior: ScrollBehavior::Instant,
            interrupt_animation: false,
            timestamp: self.frame_time(),
        })
    }

    pub fn scroll_viewport_by(&mut self, x: f64, y: f64) {
        self.scroll_viewport_by_has_changed(x, y);
    }

    /// Scroll the viewport by the given values
    pub fn scroll_viewport_by_has_changed(&mut self, x: f64, y: f64) -> bool {
        self.scroll(ScrollRequest {
            target: ScrollTarget::Viewport,
            amount: ScrollAmount::By(Point { x: -x, y: -y }),
            overflow: ScrollOverflow::Clamp,
            source: ScrollSource::User,
            behavior: ScrollBehavior::Instant,
            interrupt_animation: false,
            timestamp: self.frame_time(),
        })
    }

    pub(crate) fn scroll_target_by(
        &mut self,
        target: ScrollTarget,
        scroll_x: f64,
        scroll_y: f64,
        overflow: ScrollOverflow,
        timestamp: Timestamp,
    ) -> bool {
        self.scroll(ScrollRequest {
            target,
            amount: ScrollAmount::By(Point {
                x: -scroll_x,
                y: -scroll_y,
            }),
            overflow,
            source: ScrollSource::User,
            behavior: ScrollBehavior::Instant,
            // A user-initiated scroll aborts any smooth scroll in progress, so that the
            // two do not fight over the scroll offset for the rest of the animation.
            interrupt_animation: true,
            timestamp,
        })
    }

    pub(crate) fn scroll_chain_by(
        &mut self,
        anchor_node_id: Option<NodeId>,
        scroll_x: f64,
        scroll_y: f64,
        timestamp: Timestamp,
    ) -> bool {
        self.scroll_target_by(
            anchor_node_id.map_or(ScrollTarget::Viewport, ScrollTarget::Node),
            scroll_x,
            scroll_y,
            ScrollOverflow::Chain,
            timestamp,
        )
    }

    pub(crate) fn is_valid_scroll_target(&self, target: ScrollTarget) -> bool {
        let ScrollTarget::Node(node_id) = target else {
            return true;
        };
        let Some(node) = self.nodes.get(node_id) else {
            return false;
        };
        if !node.has_boxes() {
            return false;
        }
        let mut current = node.parent;
        while let Some(parent_id) = current {
            let Some(parent) = self.nodes.get(parent_id) else {
                return false;
            };
            if !parent.flags.is_in_document()
                || parent
                    .display_style()
                    .is_some_and(|d| d.inside() == DisplayInside::None)
            {
                return false;
            }
            current = parent.parent;
        }
        true
    }

    fn viewport_can_scroll(&self, delta: Point<f64>) -> bool {
        let (current, min, max) = self.scroll_state(ScrollTarget::Viewport, false);
        (delta.x != 0.0 && can_scroll_axis(current.x, min.x, max.x, delta.x))
            || (delta.y != 0.0 && can_scroll_axis(current.y, min.y, max.y, delta.y))
    }

    fn node_accepts_wheel_scroll(&self, node_id: NodeId, delta: Point<f64>) -> bool {
        let Some(node) = self.nodes.get(node_id) else {
            return false;
        };

        if let Some(sub_doc) = node.subdoc() {
            let sub = sub_doc.inner();
            let sub_target = sub.resolve_wheel_scroll_target(sub.get_hover_node_id(), delta);
            let sub_can_scroll = match sub_target {
                ScrollTarget::Node(id) => sub.node_accepts_wheel_scroll(id, delta),
                ScrollTarget::Viewport => sub.viewport_can_scroll(delta),
            };
            let contains = node.contains_overscroll();
            return sub_can_scroll
                || (delta.x != 0.0 && contains.x)
                || (delta.y != 0.0 && contains.y);
        }

        if let Some(input) = node.element_data().and_then(|el| el.text_input_data()) {
            let layout = node.final_layout();
            let max_offset = input
                .max_scroll_offset(layout.content_box_width(), layout.content_box_height())
                as f64;
            let current = input.scroll_offset as f64;
            let contains = node.contains_overscroll();
            let accepts_x = delta.x != 0.0
                && ((!input.is_multiline && can_scroll_axis(current, 0.0, max_offset, delta.x))
                    || contains.x);
            let accepts_y = delta.y != 0.0
                && ((input.is_multiline && can_scroll_axis(current, 0.0, max_offset, delta.y))
                    || contains.y);
            return accepts_x || accepts_y;
        }

        if !node.is_scroll_container() {
            return false;
        }
        let Some(styles) = node.primary_styles() else {
            return false;
        };
        let box_style = styles.get_box();
        let (min, max) = node_scroll_range(node, false);
        let current = *node.scroll_offset();
        let contains = node.contains_overscroll();
        let accepts_x = delta.x != 0.0
            && ((box_style.overflow_x.is_scrollable()
                && can_scroll_axis(current.x, min.x, max.x, delta.x))
                || contains.x);
        let accepts_y = delta.y != 0.0
            && ((box_style.overflow_y.is_scrollable()
                && can_scroll_axis(current.y, min.y, max.y, delta.y))
                || contains.y);
        accepts_x || accepts_y
    }

    pub(crate) fn resolve_wheel_scroll_target(
        &self,
        start: Option<NodeId>,
        delta: Point<f64>,
    ) -> ScrollTarget {
        let mut current = start.map_or(ScrollTarget::Viewport, ScrollTarget::Node);
        loop {
            let canonical = self.canonical_scroll_target(current);
            let ScrollTarget::Node(node_id) = canonical else {
                return ScrollTarget::Viewport;
            };
            if self.node_accepts_wheel_scroll(node_id, delta) {
                return ScrollTarget::Node(node_id);
            }
            let Some(next) = self.next_scroller_in_chain(canonical) else {
                return ScrollTarget::Viewport;
            };
            current = next;
        }
    }

    /// Duration of an animated scroll.
    const SMOOTH_SCROLL_DURATION: Duration = Duration::from_millis(300);

    /// Resolve the viewport's effective `overflow-x` / `overflow-y` per CSS Overflow 3 §3.3:
    /// taken from the root element (`<html>`), propagating from `<body>` when the root element
    /// has `overflow: visible` on both axes. Returns `(overflow_x, overflow_y, propagated_from_body)`.
    fn viewport_overflow(&self) -> (Overflow, Overflow, bool) {
        let Some(root) = self.try_root_element() else {
            return (Overflow::Visible, Overflow::Visible, false);
        };
        let (root_x, root_y) = root
            .primary_styles()
            .map(|styles| (styles.clone_overflow_x(), styles.clone_overflow_y()))
            .unwrap_or((Overflow::Visible, Overflow::Visible));
        if root_x == Overflow::Visible
            && root_y == Overflow::Visible
            && let Some(body) = self.find_body_node()
            && let Some(styles) = body.primary_styles()
            && styles.clone_display().inside() != DisplayInside::None
        {
            return (styles.clone_overflow_x(), styles.clone_overflow_y(), true);
        }
        (root_x, root_y, false)
    }

    /// Returns the current, minimum and maximum scroll offsets for the given
    /// scroll target. `include_hidden` controls whether
    /// `overflow: hidden` axes count as scrollable (they do for programmatic scrolls,
    /// which apply to any scrolling box, but not for user scrolls).
    pub(crate) fn scroll_state(
        &self,
        target: ScrollTarget,
        include_hidden: bool,
    ) -> (Point<f64>, Point<f64>, Point<f64>) {
        match self.canonical_scroll_target(target) {
            ScrollTarget::Viewport => {
                let (overflow_x, overflow_y, propagated_from_body) = self.viewport_overflow();
                let can_x_scroll = viewport_axis_scrollable(overflow_x, include_hidden);
                let can_y_scroll = viewport_axis_scrollable(overflow_y, include_hidden);

                // The viewport scrolls the root element's scrollable overflow, which includes
                // both the root element itself and any content which overflows it (e.g. when
                // the root element has a fixed height but its content is taller). A document
                // without a root element has no scrollable content.
                let (mut content_width, mut content_height) = match self.try_root_element() {
                    Some(root) => {
                        let layout = root.final_layout();
                        (
                            layout.size.width.max(root.scroll_width()) as f64,
                            layout.size.height.max(root.scroll_height()) as f64,
                        )
                    }
                    None => (0.0, 0.0),
                };
                // When `<body>`'s overflow propagates to the viewport (CSS Overflow 3 §3.3),
                // `<body>` itself behaves as `overflow: visible` rather than clipping its
                // overflow, so include `<body>`'s overflow extent even if `<body>` has a
                // definite height (e.g. `height: 100%`).
                if propagated_from_body && let Some(body) = self.find_body_node() {
                    let body_layout = body.final_layout();
                    content_width = content_width.max(
                        (body_layout.location.x + body_layout.size.width.max(body.scroll_width()))
                            as f64,
                    );
                    content_height = content_height.max(
                        (body_layout.location.y + body_layout.size.height.max(body.scroll_height()))
                            as f64,
                    );
                }
                let scale = self.viewport.scale() as f64;
                let window_width = self.viewport.window_size.0 as f64 / scale;
                let window_height = self.viewport.window_size.1 as f64 / scale;
                let current = self.viewport_scroll();
                let raw_max_x = (content_width - window_width).max(0.0);
                let raw_max_y = (content_height - window_height).max(0.0);

                let (min_x, max_x) = if can_x_scroll {
                    (0.0, raw_max_x)
                } else if !include_hidden && matches!(overflow_x, Overflow::Hidden | Overflow::Clip)
                {
                    (current.x, current.x)
                } else {
                    (0.0, 0.0)
                };
                let (min_y, max_y) = if can_y_scroll {
                    (0.0, raw_max_y)
                } else if !include_hidden && matches!(overflow_y, Overflow::Hidden | Overflow::Clip)
                {
                    (current.y, current.y)
                } else {
                    (0.0, 0.0)
                };
                (
                    current,
                    Point { x: min_x, y: min_y },
                    Point { x: max_x, y: max_y },
                )
            }
            ScrollTarget::Node(node_id) => {
                let Some(node) = self.nodes.get(node_id) else {
                    return (Point::ZERO, Point::ZERO, Point::ZERO);
                };

                let (min, max) = node_scroll_range(node, include_hidden);
                (*node.scroll_offset(), min, max)
            }
        }
    }

    /// Start a smooth (animated) scroll towards the given absolute scroll offset. The
    /// animation is advanced each frame in [`BaseDocument::resolve_scroll_animation`].
    fn start_scroll_animation(&mut self, target: ScrollTarget, end: Point<f64>) {
        let start = self.scroll_state(target, true).0;

        self.scroll_animation = ScrollAnimationState::ScrollTo(ScrollToState {
            target,
            start,
            end,
            start_time: None,
            duration: Self::SMOOTH_SCROLL_DURATION,
        });

        // Ensure the frame loop runs so the animation is driven to completion.
        self.shell_provider.request_redraw();
    }

    fn should_scroll_smoothly(&self, target: ScrollTarget, behavior: ScrollBehavior) -> bool {
        match behavior {
            ScrollBehavior::Auto => {
                let styled_node = match target {
                    ScrollTarget::Node(node_id) => self.nodes.get(node_id),
                    ScrollTarget::Viewport => self.try_root_element(),
                };
                styled_node.is_some_and(|node| {
                    node.primary_styles().is_some_and(|style| {
                        style.clone_scroll_behavior()
                            == style::computed_values::scroll_behavior::T::Smooth
                    })
                })
            }
            ScrollBehavior::Instant => false,
            ScrollBehavior::Smooth => true,
        }
    }

    /// Scroll an element to the given absolute scroll offset in CSS pixels.
    ///
    /// Unlike a user-initiated scroll, a programmatic scroll targets exactly one scroller:
    /// scroll the element cannot consume is discarded rather than transferred to an ancestor.
    pub fn scroll_to(&mut self, node_id: NodeId, x: f64, y: f64, behavior: ScrollBehavior) {
        self.scroll_programmatically(node_id, ScrollAmount::To(Point { x, y }), behavior);
    }

    /// Scroll an element by the given relative offset in CSS pixels.
    pub fn scroll_by(&mut self, node_id: NodeId, x: f64, y: f64, behavior: ScrollBehavior) {
        self.scroll_programmatically(node_id, ScrollAmount::By(Point { x, y }), behavior);
    }

    fn scroll_programmatically(
        &mut self,
        node_id: NodeId,
        amount: ScrollAmount,
        behavior: ScrollBehavior,
    ) {
        if self.nodes.get(node_id).is_none() {
            return;
        }

        self.scroll(ScrollRequest {
            target: ScrollTarget::Node(node_id),
            amount,
            overflow: ScrollOverflow::Clamp,
            source: ScrollSource::Programmatic,
            behavior,
            interrupt_animation: true,
            timestamp: self.frame_time(),
        });
    }

    /// Resolve the computed `scroll-padding-{top,right,bottom,left}` of `node_id` to
    /// non-negative CSS pixels `[top, right, bottom, left]`.
    ///
    /// Percentages resolve against the scrollport dimensions: the viewport size for the root
    /// element, or `(client_width, client_height)` for inner scroll containers. Returns `[0.0; 4]`
    /// for missing, detached, or unstyled nodes without panicking.
    pub fn resolved_scroll_padding(&self, node_id: NodeId) -> [f64; 4] {
        let Some(node) = self.nodes.get(node_id) else {
            return [0.0; 4];
        };
        if !node.flags.is_in_document() {
            return [0.0; 4];
        }
        let Some(styles) = node.primary_styles() else {
            return [0.0; 4];
        };
        let is_root = self
            .try_root_element()
            .is_some_and(|root| root.id == node_id);
        let (scrollport_width, scrollport_height) = if is_root {
            let raw_scale = self.viewport.scale() as f64;
            let scale = if raw_scale.is_finite() && raw_scale > 0.0 {
                raw_scale
            } else {
                1.0
            };
            (
                self.viewport.window_size.0 as f64 / scale,
                self.viewport.window_size.1 as f64 / scale,
            )
        } else if node.try_layout_data().is_some() {
            (node.client_width() as f64, node.client_height() as f64)
        } else {
            (0.0, 0.0)
        };
        let (top, right, bottom, left) =
            resolve_scroll_padding_sides(&styles, scrollport_width, scrollport_height);
        [top, right, bottom, left]
    }

    fn aligned_scroll_offset(
        current: f64,
        viewport_size: f64,
        target_start: f64,
        target_size: f64,
        position: ScrollLogicalPosition,
        pad_start: f64,
        pad_end: f64,
    ) -> f64 {
        let viewport_size = if viewport_size.is_finite() && viewport_size > 0.0 {
            viewport_size
        } else {
            0.0
        };
        let raw_start = if pad_start.is_finite() && pad_start > 0.0 {
            pad_start
        } else {
            0.0
        };
        let raw_end = if pad_end.is_finite() && pad_end > 0.0 {
            pad_end
        } else {
            0.0
        };
        let total_pad = raw_start + raw_end;
        let (pad_start, pad_end) = if total_pad > viewport_size && total_pad > 0.0 {
            let scale = viewport_size / total_pad;
            (raw_start * scale, raw_end * scale)
        } else {
            (raw_start, raw_end)
        };

        let target_end = target_start + target_size;
        match position {
            ScrollLogicalPosition::Start => target_start - pad_start,
            ScrollLogicalPosition::Center => {
                target_start - (pad_start + viewport_size - pad_end) / 2.0 + target_size / 2.0
            }
            ScrollLogicalPosition::End => target_end - (viewport_size - pad_end),
            ScrollLogicalPosition::Nearest => {
                let visible_start = current + pad_start;
                let visible_end = current + viewport_size - pad_end;
                if (target_start >= visible_start && target_end <= visible_end)
                    || (target_start <= visible_start && target_end >= visible_end)
                {
                    current
                } else {
                    let start_offset = target_start - pad_start;
                    let end_offset = target_end - (viewport_size - pad_end);
                    if (start_offset - current).abs() < (end_offset - current).abs() {
                        start_offset
                    } else {
                        end_offset
                    }
                }
            }
        }
    }

    /// Whether style or layout needs to be resolved before reading computed
    /// styles or layout geometry for `node_id` and its ancestor chain.
    fn needs_layout_resolve_for_node(&self, node_id: NodeId) -> bool {
        let root = self.root_node();
        if root.has_dirty_descendants() || root.has_damaged_descendants() {
            return true;
        }
        let mut current = Some(node_id);
        while let Some(id) = current {
            let Some(node) = self.nodes.get(id) else {
                break;
            };
            if node.is_element()
                && (node.primary_styles().is_none() || node.try_layout_data().is_none())
            {
                return true;
            }
            current = node.parent;
        }
        false
    }

    /// Scroll the viewport or ancestor scroll container so that the given element has the requested alignment in each axis.
    pub fn scroll_into_view(
        &mut self,
        node_id: NodeId,
        behavior: ScrollBehavior,
        vertical: ScrollLogicalPosition,
        horizontal: ScrollLogicalPosition,
    ) {
        let Some(node) = self.nodes.get(node_id) else {
            return;
        };
        if !node.flags.is_in_document() {
            return;
        }

        // Resolve style and layout before inspecting `position: fixed`, scroll
        // containers, or box geometry so freshly mounted or mutated subtrees do
        // not fall back to unstyled defaults and zeroed coordinates.
        if self.needs_layout_resolve_for_node(node_id) {
            self.resolve_at_frame_time();
        }

        let Some(node) = self.nodes.get(node_id) else {
            return;
        };
        // Per W3C CSSOM View §6.1, an element without a layout box (e.g.
        // `display: none`, `display: contents`, unstyled descendant of
        // `display: none`, or detached) must not scroll the viewport.
        if node.primary_styles().is_none()
            || node.try_layout_data().is_none()
            || !self.is_valid_scroll_target(ScrollTarget::Node(node_id))
        {
            return;
        }

        // If target itself is fixed, halt viewport scrolling per W3C CSSOM View §6.1
        let is_target_fixed = node
            .primary_styles()
            .is_some_and(|styles| matches!(styles.clone_position(), Position::Fixed));
        if is_target_fixed {
            return;
        }

        let Some(root_id) = self.try_root_element().map(|root| root.id) else {
            return;
        };

        // Ancestor Resolution:
        // Traverse upwards via node.parent to find the innermost scroll container.
        let mut target_container = None;
        let mut current_id = node.parent;

        while let Some(ancestor_id) = current_id {
            if ancestor_id == root_id {
                break;
            }
            let Some(ancestor) = self.nodes.get(ancestor_id) else {
                break;
            };

            let is_fixed = ancestor
                .primary_styles()
                .is_some_and(|styles| matches!(styles.clone_position(), Position::Fixed));

            let (_current, _min, max) = self.scroll_state(ScrollTarget::Node(ancestor_id), false);
            let (can_scroll_x, can_scroll_y) = ancestor
                .primary_styles()
                .map(|styles| {
                    (
                        matches!(styles.clone_overflow_x(), Overflow::Scroll | Overflow::Auto)
                            && max.x > 0.5,
                        matches!(styles.clone_overflow_y(), Overflow::Scroll | Overflow::Auto)
                            && max.y > 0.5,
                    )
                })
                .unwrap_or((false, false));

            if can_scroll_x || can_scroll_y {
                target_container = Some(ancestor_id);
                break;
            }

            if is_fixed {
                // Halt viewport scrolling and do not scroll root (per W3C CSSOM View §6.1)
                return;
            }

            current_id = ancestor.parent;
        }

        let target_container = target_container.unwrap_or(root_id);

        let node_abs =
            node.absolute_position(node.scroll_offset().x as f32, node.scroll_offset().y as f32);
        let target_size = node.final_layout().size;

        let (
            viewport_width,
            viewport_height,
            target_start_x,
            target_start_y,
            current,
            min,
            max,
            can_scroll_x,
            can_scroll_y,
        ) = if target_container == root_id {
            let scale = self.viewport.scale() as f64;
            let viewport_width = self.viewport.window_size.0 as f64 / scale;
            let viewport_height = self.viewport.window_size.1 as f64 / scale;
            let (current, min, max) = self.scroll_state(ScrollTarget::Viewport, false);
            let can_scroll_x = max.x - min.x > 0.5;
            let can_scroll_y = max.y - min.y > 0.5;
            (
                viewport_width,
                viewport_height,
                node_abs.x as f64,
                node_abs.y as f64,
                current,
                min,
                max,
                can_scroll_x,
                can_scroll_y,
            )
        } else {
            let Some(container) = self.nodes.get(target_container) else {
                return;
            };
            let container_abs = container.absolute_position(0.0, 0.0);
            let container_border = container.final_layout().border;
            let target_start_x = (node_abs.x - container_abs.x - container_border.left) as f64;
            let target_start_y = (node_abs.y - container_abs.y - container_border.top) as f64;
            let viewport_width = container.client_width() as f64;
            let viewport_height = container.client_height() as f64;
            let (current, min, max) =
                self.scroll_state(ScrollTarget::Node(target_container), false);
            let (can_scroll_x, can_scroll_y) = container
                .primary_styles()
                .map(|styles| {
                    (
                        matches!(styles.clone_overflow_x(), Overflow::Scroll | Overflow::Auto)
                            && max.x - min.x > 0.5,
                        matches!(styles.clone_overflow_y(), Overflow::Scroll | Overflow::Auto)
                            && max.y - min.y > 0.5,
                    )
                })
                .unwrap_or((false, false));
            (
                viewport_width,
                viewport_height,
                target_start_x,
                target_start_y,
                current,
                min,
                max,
                can_scroll_x,
                can_scroll_y,
            )
        };

        let [pad_top, pad_right, pad_bottom, pad_left] =
            self.resolved_scroll_padding(target_container);

        let aligned_x = Self::aligned_scroll_offset(
            current.x,
            viewport_width,
            target_start_x,
            target_size.width as f64,
            horizontal,
            pad_left,
            pad_right,
        );
        let aligned_y = Self::aligned_scroll_offset(
            current.y,
            viewport_height,
            target_start_y,
            target_size.height as f64,
            vertical,
            pad_top,
            pad_bottom,
        );

        let target_x = if can_scroll_x {
            aligned_x.clamp(min.x, max.x.max(min.x))
        } else {
            current.x
        };
        let target_y = if can_scroll_y {
            aligned_y.clamp(min.y, max.y.max(min.y))
        } else {
            current.y
        };

        self.scroll_to(target_container, target_x, target_y, behavior);
    }

    /// Scroll ancestor scroll containers and the viewport just enough (`Nearest`) to make
    /// `node_id` visible on focus, without requesting an extra redraw.
    pub(crate) fn scroll_into_view_for_focus(&mut self, node_id: NodeId) -> bool {
        let Some(node) = self.nodes.get(node_id) else {
            return false;
        };
        if node
            .element_data()
            .is_none_or(|el| el.layout_data.is_none())
        {
            return false;
        }

        let target_size = node.final_layout().size;
        let target_width = target_size.width as f64;
        let target_height = target_size.height as f64;
        let root_id = self.try_root_element().map(|root| root.id);

        let mut rect_x = 0.0_f32;
        let mut rect_y = 0.0_f32;
        let mut current_id = node_id;
        let mut changed = false;

        while let Some(parent_id) = self
            .nodes
            .get(current_id)
            .and_then(|n| n.containing_block())
        {
            // A fixed-position box whose containing block is the root element is
            // positioned against the viewport and does not scroll with it (W3C
            // CSSOM View §6.1; matches `paint_tree::hoisted_child_position`). A
            // fixed box contained by a transformed ancestor scrolls with it.
            if self.nodes[current_id].position() == Position::Fixed
                && (self.nodes[parent_id].containing_block().is_none()
                    || Some(parent_id) == root_id)
            {
                return changed;
            }

            let loc = self.nodes[current_id].final_layout().location;
            rect_x += loc.x;
            rect_y += loc.y;

            if Some(parent_id) != root_id {
                let (cur, min, max) = self.scroll_state(ScrollTarget::Node(parent_id), false);
                if max.x > min.x || max.y > min.y {
                    let [pad_top, pad_right, pad_bottom, pad_left] =
                        self.resolved_scroll_padding(parent_id);
                    let parent = &self.nodes[parent_id];
                    let border = parent.final_layout().border;
                    let client_w = parent.client_width() as f64;
                    let client_h = parent.client_height() as f64;
                    let target_in_pad_x = (rect_x - border.left) as f64;
                    let target_in_pad_y = (rect_y - border.top) as f64;
                    let next = Point {
                        x: Self::aligned_scroll_offset(
                            cur.x,
                            client_w,
                            target_in_pad_x,
                            target_width,
                            ScrollLogicalPosition::Nearest,
                            pad_left,
                            pad_right,
                        )
                        .clamp(min.x, max.x),
                        y: Self::aligned_scroll_offset(
                            cur.y,
                            client_h,
                            target_in_pad_y,
                            target_height,
                            ScrollLogicalPosition::Nearest,
                            pad_top,
                            pad_bottom,
                        )
                        .clamp(min.y, max.y),
                    };
                    if next != cur {
                        *self.nodes[parent_id].scroll_offset_mut() = next;
                        self.nodes.bump_geometry_generation();
                        self.show_scrollbars(parent_id);
                        changed = true;
                    }
                }
            }

            let parent_scroll = *self.nodes[parent_id].scroll_offset();
            rect_x -= parent_scroll.x as f32;
            rect_y -= parent_scroll.y as f32;
            current_id = parent_id;
        }

        if let Some(node) = self.nodes.get(current_id) {
            let loc = node.final_layout().location;
            rect_x += loc.x;
            rect_y += loc.y;
        }

        if self.viewport.window_size.0 > 0 && self.viewport.window_size.1 > 0 {
            let (cur, min, max) = self.scroll_state(ScrollTarget::Viewport, false);
            if max.x > min.x || max.y > min.y {
                let [pad_top, pad_right, pad_bottom, pad_left] = root_id
                    .map(|id| self.resolved_scroll_padding(id))
                    .unwrap_or([0.0; 4]);
                let scale = self.viewport.scale() as f64;
                let vp_w = self.viewport.window_size.0 as f64 / scale;
                let vp_h = self.viewport.window_size.1 as f64 / scale;
                let next = Point {
                    x: Self::aligned_scroll_offset(
                        cur.x,
                        vp_w,
                        rect_x as f64,
                        target_width,
                        ScrollLogicalPosition::Nearest,
                        pad_left,
                        pad_right,
                    )
                    .clamp(min.x, max.x),
                    y: Self::aligned_scroll_offset(
                        cur.y,
                        vp_h,
                        rect_y as f64,
                        target_height,
                        ScrollLogicalPosition::Nearest,
                        pad_top,
                        pad_bottom,
                    )
                    .clamp(min.y, max.y),
                };
                if next != cur {
                    self.set_viewport_scroll(next);
                    changed = true;
                }
            }
        }

        changed
    }

    /// Resolve a URL fragment (the `#...` part of a URL) to a scroll target.
    ///
    /// Returns `None` if the fragment matches no element and is not a top-of-document
    /// fragment. Otherwise returns `Some(target)`, where `target` is `Some(node_id)` for
    /// the element to scroll to, or `None` to scroll to the top of the document (matching
    /// browser behaviour for empty and `top` fragments).
    fn resolve_fragment_scroll_target(&self, fragment: &str) -> Option<Option<NodeId>> {
        if fragment.is_empty() {
            return Some(None);
        }

        // HTML looks up the literal fragment before trying its UTF-8 decoded form.
        // Avoid a second named-anchor search when decoding did not change it.
        if let Some(node_id) = self.get_fragment_target(fragment) {
            return Some(Some(node_id));
        }

        let decoded = percent_encoding::percent_decode_str(fragment).decode_utf8_lossy();
        if decoded != fragment
            && let Some(node_id) = self.get_fragment_target(&decoded)
        {
            return Some(Some(node_id));
        }

        decoded.eq_ignore_ascii_case("top").then_some(None)
    }

    fn scroll_to_fragment_with_behavior(
        &mut self,
        fragment: &str,
        behavior: ScrollBehavior,
    ) -> bool {
        match self.resolve_fragment_scroll_target(fragment) {
            Some(Some(node_id)) => {
                self.scroll_into_view(
                    node_id,
                    behavior,
                    ScrollLogicalPosition::Start,
                    ScrollLogicalPosition::Nearest,
                );
                true
            }
            Some(None) => {
                let root_id = self.root_element().id;
                self.scroll_to(root_id, 0.0, 0.0, behavior);
                true
            }
            None => false,
        }
    }

    /// Scroll to the element targeted by the given URL fragment (the `#...` part of a URL).
    ///
    /// An empty fragment (or a `top` fragment that matches no element) scrolls to the top
    /// of the document, matching browser behaviour. Returns `true` if a scroll target was
    /// found.
    pub fn scroll_to_fragment(&mut self, fragment: &str) -> bool {
        self.scroll_to_fragment_with_behavior(fragment, ScrollBehavior::Auto)
    }

    /// Like [`BaseDocument::scroll_to_fragment`], but animates the viewport towards the
    /// target instead of jumping instantly. Returns `true` if a scroll target was found.
    pub fn scroll_to_fragment_smooth(&mut self, fragment: &str) -> bool {
        self.scroll_to_fragment_with_behavior(fragment, ScrollBehavior::Smooth)
    }

    /// Advance the scroll animation in progress (if any) to the current frame time.
    pub fn resolve_scroll_animation(&mut self) {
        let now = self.frame_time();
        match &mut self.scroll_animation {
            ScrollAnimationState::Fling(fling_state) => {
                let time_diff_ms = (now - fling_state.last_seen_time).as_secs_f64() * 1000.0;
                if time_diff_ms == 0.0 {
                    return;
                }

                // 0.95 @ 60fps normalized to actual frame times
                let deceleration = 0.95f64.powf(time_diff_ms / 16.66666);

                fling_state.x_velocity *= deceleration;
                fling_state.y_velocity *= deceleration;
                fling_state.last_seen_time = now;
                let fling_state = fling_state.clone();

                let dx = fling_state.x_velocity * time_diff_ms;
                let dy = fling_state.y_velocity * time_diff_ms;

                self.scroll_chain_by(Some(fling_state.target), dx, dy, now);
                if fling_state.x_velocity.abs() < 0.1 && fling_state.y_velocity.abs() < 0.1 {
                    self.scroll_animation = ScrollAnimationState::None;
                }
            }
            ScrollAnimationState::ScrollTo(scroll_to) => {
                scroll_to.start_time.get_or_insert(now);
                let scroll_to = scroll_to.clone();
                // Normalised progress through the animation, clamped to [0, 1].
                let progress = scroll_to.progress(now);
                let eased = ease_in_out_cubic(progress);

                // Interpolate the target offset and move to it.
                let target = Point {
                    x: scroll_to.start.x + (scroll_to.end.x - scroll_to.start.x) * eased,
                    y: scroll_to.start.y + (scroll_to.end.y - scroll_to.start.y) * eased,
                };
                if self.write_scroll_offset(scroll_to.target, target, now) {
                    self.track_scroll(scroll_to.target);
                }

                if progress >= 1.0 {
                    self.scroll_animation = ScrollAnimationState::None;
                }
            }
            ScrollAnimationState::None => {
                // Do nothing
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};
    use blitz_traits::shell::{ColorScheme, Viewport};

    fn make_test_doc() -> (BaseDocument, NodeId) {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html"), vec![]);
        let body = mutator.create_element(
            qual_name!("body"),
            vec![Attribute {
                name: qual_name!("style"),
                value: "margin: 0; width: 800px; height: 600px;".to_string(),
            }],
        );
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        (doc, body)
    }

    fn create_styled_div(doc: &mut BaseDocument, style: &str) -> NodeId {
        let full_style = if style.contains("display:") {
            style.to_string()
        } else {
            format!("display: block; {style}")
        };
        let mut mutator = doc.mutate();
        mutator.create_element(
            qual_name!("div"),
            vec![Attribute {
                name: qual_name!("style"),
                value: full_style,
            }],
        )
    }

    #[test]
    fn scroll_into_view_overflow_auto_container_scrolls_container_not_viewport() {
        let (mut doc, body) = make_test_doc();
        let container = create_styled_div(
            &mut doc,
            "width: 300px; height: 200px; overflow-y: auto; overflow-x: hidden;",
        );
        let spacer = create_styled_div(&mut doc, "width: 100px; height: 500px;");
        let child = create_styled_div(&mut doc, "width: 100px; height: 50px;");

        {
            let mut mutator = doc.mutate();
            mutator.append_children(container, &[spacer, child]);
            mutator.append_children(body, &[container]);
        }

        doc.resolve_at_frame_time();

        doc.scroll_into_view(
            child,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );

        let container_scroll = *doc.nodes[container].scroll_offset();
        let viewport_scroll = doc.viewport_scroll();

        assert!(
            container_scroll.y > 0.0,
            "expected container to scroll, got {container_scroll:?}"
        );
        assert_eq!(
            viewport_scroll,
            Point { x: 0.0, y: 0.0 },
            "expected viewport to remain at (0, 0), got {viewport_scroll:?}"
        );
    }

    #[test]
    fn scroll_into_view_inside_position_fixed_does_not_scroll_viewport() {
        let (mut doc, body) = make_test_doc();
        let body_spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");
        let fixed_container = create_styled_div(
            &mut doc,
            "position: fixed; top: 100px; left: 100px; width: 200px; height: 200px;",
        );
        let child = create_styled_div(&mut doc, "width: 50px; height: 50px;");

        {
            let mut mutator = doc.mutate();
            mutator.append_children(fixed_container, &[child]);
            mutator.append_children(body, &[body_spacer, fixed_container]);
        }

        doc.resolve_at_frame_time();

        doc.scroll_into_view(
            child,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );

        let viewport_scroll = doc.viewport_scroll();
        assert_eq!(
            viewport_scroll,
            Point { x: 0.0, y: 0.0 },
            "expected fixed container child scroll_into_view to not scroll viewport, got {viewport_scroll:?}"
        );
    }

    #[test]
    fn scroll_into_view_target_itself_fixed_does_not_scroll_viewport() {
        let (mut doc, body) = make_test_doc();
        let body_spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");
        let fixed_child = create_styled_div(
            &mut doc,
            "position: fixed; top: 500px; left: 0px; width: 100px; height: 50px;",
        );

        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[body_spacer, fixed_child]);
        }

        doc.resolve_at_frame_time();

        doc.scroll_into_view(
            fixed_child,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );

        let viewport_scroll = doc.viewport_scroll();
        assert_eq!(
            viewport_scroll,
            Point { x: 0.0, y: 0.0 },
            "expected fixed target to not scroll viewport, got {viewport_scroll:?}"
        );
    }

    #[test]
    fn scroll_into_view_offsets_clamped_non_negative() {
        let (mut doc, body) = make_test_doc();
        let container = create_styled_div(
            &mut doc,
            "width: 300px; height: 300px; overflow-y: auto; overflow-x: auto;",
        );
        let child = create_styled_div(&mut doc, "width: 50px; height: 50px;");
        let spacer = create_styled_div(&mut doc, "width: 600px; height: 600px;");

        {
            let mut mutator = doc.mutate();
            mutator.append_children(container, &[child, spacer]);
            mutator.append_children(body, &[container]);
        }

        doc.resolve_at_frame_time();

        doc.scroll_into_view(
            child,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Center,
            ScrollLogicalPosition::Center,
        );

        let container_scroll = *doc.nodes[container].scroll_offset();
        assert!(
            container_scroll.x >= 0.0,
            "expected x >= 0.0, got {}",
            container_scroll.x
        );
        assert!(
            container_scroll.y >= 0.0,
            "expected y >= 0.0, got {}",
            container_scroll.y
        );
        assert_eq!(
            container_scroll,
            Point { x: 0.0, y: 0.0 },
            "expected clamped to (0, 0), got {container_scroll:?}"
        );
    }

    #[test]
    fn scroll_into_view_fallback_to_viewport_when_no_scroll_container() {
        let (mut doc, body) = make_test_doc();
        let spacer = create_styled_div(&mut doc, "width: 100px; height: 1000px;");
        let child = create_styled_div(&mut doc, "width: 100px; height: 50px;");

        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[spacer, child]);
        }

        doc.resolve_at_frame_time();

        doc.scroll_into_view(
            child,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );

        let viewport_scroll = doc.viewport_scroll();
        assert!(
            viewport_scroll.y > 0.0,
            "expected viewport to scroll for root child, got {viewport_scroll:?}"
        );
        assert!(
            viewport_scroll.x >= 0.0 && viewport_scroll.y >= 0.0,
            "expected non-negative scroll offsets"
        );
    }

    #[test]
    fn body_overflow_hidden_blocks_user_scroll_and_preserves_existing_offset() {
        let (mut doc, body) = make_test_doc();
        let spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[spacer]);
        }
        doc.resolve_at_frame_time();

        // Scroll viewport down before locking body overflow.
        assert!(doc.scroll_viewport_by_has_changed(0.0, -250.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 250.0 });

        // Lock body overflow (CSS Overflow 3 §3.3 propagation from <body> to viewport).
        {
            let mut mutator = doc.mutate();
            mutator.set_attribute(
                body,
                qual_name!("style"),
                "margin: 0; width: 800px; height: 600px; overflow: hidden;",
            );
        }
        doc.resolve_at_frame_time();

        // Existing scroll offset must be preserved across resolve/clamp_viewport_scroll.
        assert_eq!(
            doc.viewport_scroll(),
            Point { x: 0.0, y: 250.0 },
            "body overflow: hidden must not reset existing viewport_scroll on resolve"
        );

        // viewport_can_scroll must reject both up and down wheel attempts.
        assert!(!doc.viewport_can_scroll(Point { x: 0.0, y: 50.0 }));
        assert!(!doc.viewport_can_scroll(Point { x: 0.0, y: -50.0 }));

        // User wheel scrolling in either direction must fail and preserve the existing offset.
        assert!(!doc.scroll_viewport_by_has_changed(0.0, -100.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 250.0 });
        assert!(!doc.scroll_viewport_by_has_changed(0.0, 100.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 250.0 });
        assert!(!doc.scroll_chain_by(Some(spacer), 0.0, -100.0, Timestamp::ZERO));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 250.0 });

        // Programmatic scrollTo on the root element still works for overflow: hidden.
        let root_id = doc.try_root_element().unwrap().id;
        doc.scroll_to(root_id, 0.0, 400.0, ScrollBehavior::Instant);
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 400.0 });
    }

    #[test]
    fn html_overflow_hidden_and_clip_control_viewport_scrolling() {
        let (mut doc, body) = make_test_doc();
        let html = doc.try_root_element().unwrap().id;
        let spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[spacer]);
        }
        doc.resolve_at_frame_time();

        // Scroll down while visible.
        assert!(doc.scroll_viewport_by_has_changed(0.0, -180.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 180.0 });

        // Setting overflow: hidden on <html> takes precedence over <body> (even if body is visible/auto).
        {
            let mut mutator = doc.mutate();
            mutator.set_attribute(html, qual_name!("style"), "overflow: hidden;");
            mutator.set_attribute(
                body,
                qual_name!("style"),
                "margin: 0; width: 800px; overflow: auto;",
            );
        }
        doc.resolve_at_frame_time();

        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 180.0 });
        assert!(!doc.viewport_can_scroll(Point { x: 0.0, y: 50.0 }));
        assert!(!doc.viewport_can_scroll(Point { x: 0.0, y: -50.0 }));
        assert!(!doc.scroll_viewport_by_has_changed(0.0, -50.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 180.0 });

        // Per CSS Overflow 3 §3.3, overflow: clip propagated to the viewport is interpreted as
        // hidden: user scrolling is blocked while existing offsets and programmatic scrolling work.
        {
            let mut mutator = doc.mutate();
            mutator.set_attribute(html, qual_name!("style"), "overflow: clip;");
        }
        doc.resolve_at_frame_time();

        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 180.0 });
        assert!(!doc.viewport_can_scroll(Point { x: 0.0, y: 50.0 }));
        assert!(!doc.scroll_viewport_by_has_changed(0.0, -50.0));
        doc.scroll_to(html, 0.0, 300.0, ScrollBehavior::Instant);
        assert_eq!(
            doc.viewport_scroll(),
            Point { x: 0.0, y: 300.0 },
            "overflow: clip on the viewport must allow programmatic scrolling per CSS Overflow 3 §3.3"
        );
    }

    #[test]
    fn position_fixed_inside_scrollable_ancestor_chains_to_viewport_not_dom_ancestor() {
        let (mut doc, body) = make_test_doc();
        let scroller =
            create_styled_div(&mut doc, "width: 400px; height: 200px; overflow-y: auto;");
        let scroller_content = create_styled_div(&mut doc, "width: 100px; height: 1000px;");
        let fixed_modal = create_styled_div(
            &mut doc,
            "position: fixed; top: 50px; left: 50px; width: 200px; height: 150px;",
        );
        let modal_child = create_styled_div(&mut doc, "width: 100px; height: 50px;");
        let page_spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");

        {
            let mut mutator = doc.mutate();
            mutator.append_children(fixed_modal, &[modal_child]);
            mutator.append_children(scroller, &[scroller_content, fixed_modal]);
            mutator.append_children(body, &[scroller, page_spacer]);
        }
        doc.resolve_at_frame_time();

        // Wheel target resolution from inside the fixed modal must skip the DOM ancestor
        // scroller and chain to the viewport.
        assert_eq!(
            doc.resolve_wheel_scroll_target(Some(modal_child), Point { x: 0.0, y: 50.0 }),
            ScrollTarget::Viewport
        );

        // Scrolling from modal_child must scroll the viewport, NOT the DOM ancestor scroller.
        assert!(doc.scroll_chain_by(Some(modal_child), 0.0, -120.0, Timestamp::ZERO));
        assert_eq!(
            *doc.nodes[scroller].scroll_offset(),
            Point { x: 0.0, y: 0.0 },
            "fixed modal scroll chain must not scroll its scrollable DOM ancestor"
        );
        assert_eq!(
            doc.viewport_scroll(),
            Point { x: 0.0, y: 120.0 },
            "fixed modal scroll chain must target the viewport"
        );

        // When body overflow: hidden is also active, scrolling over the fixed modal moves neither.
        {
            let mut mutator = doc.mutate();
            mutator.set_attribute(
                body,
                qual_name!("style"),
                "margin: 0; width: 800px; height: 600px; overflow: hidden;",
            );
        }
        doc.resolve_at_frame_time();
        assert!(!doc.scroll_chain_by(Some(modal_child), 0.0, -100.0, Timestamp::ZERO));
        assert_eq!(
            *doc.nodes[scroller].scroll_offset(),
            Point { x: 0.0, y: 0.0 }
        );
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 120.0 });
    }

    #[test]
    fn scroll_into_view_freshly_mounted_fixed_dialog_child_preserves_viewport_scroll() {
        let (mut doc, body) = make_test_doc();
        let body_spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[body_spacer]);
        }
        doc.resolve_at_frame_time();

        assert!(doc.scroll_viewport_by_has_changed(0.0, -500.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 500.0 });

        // Mount a `position: fixed` dialog and child without calling `resolve_at_frame_time()`.
        let fixed_dialog = create_styled_div(
            &mut doc,
            "position: fixed; top: 100px; left: 100px; width: 300px; height: 200px;",
        );
        let dialog_child = create_styled_div(&mut doc, "width: 100px; height: 40px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(fixed_dialog, &[dialog_child]);
            mutator.append_children(body, &[fixed_dialog]);
        }
        assert!(doc.nodes[fixed_dialog].primary_styles().is_none());
        assert!(doc.nodes[dialog_child].try_layout_data().is_none());

        doc.scroll_into_view(
            dialog_child,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );
        assert_eq!(
            doc.viewport_scroll(),
            Point { x: 0.0, y: 500.0 },
            "freshly mounted fixed-dialog child must not reset viewport scroll"
        );

        // Freshly mounted `position: fixed` target itself must also preserve viewport scroll.
        let fixed_target = create_styled_div(
            &mut doc,
            "position: fixed; top: 80px; left: 80px; width: 120px; height: 40px;",
        );
        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[fixed_target]);
        }
        assert!(doc.nodes[fixed_target].primary_styles().is_none());

        doc.scroll_into_view(
            fixed_target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );
        assert_eq!(
            doc.viewport_scroll(),
            Point { x: 0.0, y: 500.0 },
            "scroll_into_view on a freshly mounted fixed element must not reset viewport scroll"
        );

        // Freshly mounted scrollable list inside a fixed dialog scrolls only the list.
        let fixed_modal = create_styled_div(
            &mut doc,
            "position: fixed; top: 100px; left: 100px; width: 300px; height: 200px;",
        );
        let list = create_styled_div(
            &mut doc,
            "width: 280px; height: 150px; overflow-y: auto; overflow-x: hidden;",
        );
        let list_spacer = create_styled_div(&mut doc, "width: 100px; height: 400px;");
        let list_item = create_styled_div(&mut doc, "width: 100px; height: 40px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(list, &[list_spacer, list_item]);
            mutator.append_children(fixed_modal, &[list]);
            mutator.append_children(body, &[fixed_modal]);
        }
        assert!(doc.nodes[list_item].primary_styles().is_none());

        doc.scroll_into_view(
            list_item,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );
        assert!(
            doc.nodes[list].scroll_offset().y > 0.0,
            "expected inner scrollable list inside fixed dialog to scroll"
        );
        assert_eq!(
            doc.viewport_scroll(),
            Point { x: 0.0, y: 500.0 },
            "scrolling inner list inside freshly mounted fixed dialog must not scroll viewport"
        );
    }

    #[test]
    fn scroll_into_view_boxless_nodes_preserve_viewport_scroll() {
        let (mut doc, body) = make_test_doc();
        let body_spacer = create_styled_div(&mut doc, "width: 100px; height: 2000px;");
        let toggled = create_styled_div(&mut doc, "width: 100px; height: 50px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[toggled, body_spacer]);
        }
        doc.resolve_at_frame_time();

        assert!(doc.scroll_viewport_by_has_changed(0.0, -500.0));
        assert_eq!(doc.viewport_scroll(), Point { x: 0.0, y: 500.0 });

        let hidden = create_styled_div(&mut doc, "display: none; width: 100px; height: 50px;");
        let hidden_child = create_styled_div(&mut doc, "width: 100px; height: 40px;");
        let contents = create_styled_div(&mut doc, "display: contents;");
        let detached = create_styled_div(&mut doc, "width: 100px; height: 50px;");
        {
            let mut mutator = doc.mutate();
            mutator.append_children(hidden, &[hidden_child]);
            mutator.append_children(body, &[hidden, contents]);
            mutator.set_attribute(toggled, qual_name!("style"), "display: none;");
        }

        for (label, target) in [
            ("display: none", hidden),
            ("display: none descendant", hidden_child),
            ("display: contents", contents),
            ("toggled to display: none", toggled),
            ("detached", detached),
        ] {
            doc.scroll_into_view(
                target,
                ScrollBehavior::Instant,
                ScrollLogicalPosition::Start,
                ScrollLogicalPosition::Start,
            );
            assert_eq!(
                doc.viewport_scroll(),
                Point { x: 0.0, y: 500.0 },
                "scroll_into_view on {label} node must preserve viewport scroll"
            );
        }
    }

    #[test]
    fn aligned_scroll_offset_respects_asymmetric_padding_and_degenerate_clamping() {
        // viewport_size = 200, pad_start = 10, pad_end = 30 -> optimal region [10, 170]
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                100.0,
                40.0,
                ScrollLogicalPosition::Start,
                10.0,
                30.0,
            ),
            90.0
        );
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                100.0,
                40.0,
                ScrollLogicalPosition::End,
                10.0,
                30.0,
            ),
            -30.0
        );
        // Center: target_start(100) - (10 + 200 - 30)/2 + 40/2 = 100 - 90 + 20 = 30
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                100.0,
                40.0,
                ScrollLogicalPosition::Center,
                10.0,
                30.0,
            ),
            30.0
        );

        // Nearest: target [50, 90] is inside [current(0)+10, current(0)+170] -> stays at 0
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                50.0,
                40.0,
                ScrollLogicalPosition::Nearest,
                10.0,
                30.0,
            ),
            0.0
        );
        // Nearest: target [150, 190] overflows optimal bottom (170) -> end_offset = 190 - 170 = 20
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                150.0,
                40.0,
                ScrollLogicalPosition::Nearest,
                10.0,
                30.0,
            ),
            20.0
        );
        // Nearest: target [105, 135] with current = 100 -> visible_start = 110 -> start_offset = 95
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                100.0,
                200.0,
                105.0,
                30.0,
                ScrollLogicalPosition::Nearest,
                10.0,
                30.0,
            ),
            95.0
        );

        // Degenerate padding: pad_start(80) + pad_end(120) = 200 > viewport(100)
        // Scales proportionally to (40, 60).
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                100.0,
                200.0,
                20.0,
                ScrollLogicalPosition::Start,
                80.0,
                120.0,
            ),
            160.0
        );
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                100.0,
                200.0,
                20.0,
                ScrollLogicalPosition::End,
                80.0,
                120.0,
            ),
            180.0
        );

        // Non-finite and negative padding sanitize to 0.0
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                100.0,
                40.0,
                ScrollLogicalPosition::Start,
                f64::NAN,
                -20.0,
            ),
            100.0
        );
        assert_eq!(
            BaseDocument::aligned_scroll_offset(
                0.0,
                200.0,
                100.0,
                40.0,
                ScrollLogicalPosition::End,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ),
            -60.0
        );
    }

    #[test]
    fn resolved_scroll_padding_percentage_excludes_border_and_handles_auto_and_logical_shorthands()
    {
        let (mut doc, body) = make_test_doc();
        // Border-box 240x220 with 10px border -> client_width = 220, client_height = 200
        let pct_box = create_styled_div(
            &mut doc,
            "box-sizing: border-box; width: 240px; height: 220px; border: 10px solid black; overflow: hidden; scroll-padding: 10% 25% 5% 10%;",
        );
        let auto_box = create_styled_div(
            &mut doc,
            "width: 200px; height: 200px; scroll-padding: auto;",
        );
        let logical_box = create_styled_div(
            &mut doc,
            "width: 200px; height: 200px; scroll-padding-block: 4px 24px; scroll-padding-inline: 10px 20px;",
        );
        {
            let mut mutator = doc.mutate();
            mutator.append_children(body, &[pct_box, auto_box, logical_box]);
        }
        doc.resolve_at_frame_time();

        assert_eq!(
            doc.resolved_scroll_padding(pct_box),
            [20.0, 55.0, 10.0, 22.0]
        );
        assert_eq!(doc.resolved_scroll_padding(auto_box), [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            doc.resolved_scroll_padding(logical_box),
            [4.0, 20.0, 24.0, 10.0]
        );
    }

    #[test]
    fn scroll_into_view_and_focus_honor_container_and_root_scroll_padding() {
        let (mut doc, body) = make_test_doc();
        let html = doc.try_root_element().unwrap().id;
        // Root viewport is 800x600: scroll-padding-top: 10% -> 60px, bottom: 20px
        {
            let mut mutator = doc.mutate();
            mutator.set_attribute(
                html,
                qual_name!("style"),
                "scroll-padding-top: 10%; scroll-padding-bottom: 20px;",
            );
        }

        // Inner container: 200px tall, scroll-padding-block: 10px 30px
        let container = create_styled_div(
            &mut doc,
            "width: 300px; height: 200px; overflow-y: auto; overflow-x: hidden; scroll-padding-block: 10px 30px;",
        );
        let top_spacer = create_styled_div(&mut doc, "width: 100px; height: 180px;");
        let inner_target = create_styled_div(&mut doc, "width: 100px; height: 40px;");
        let bottom_spacer = create_styled_div(&mut doc, "width: 100px; height: 400px;");

        let page_spacer = create_styled_div(&mut doc, "width: 100px; height: 900px;");
        let page_target = create_styled_div(&mut doc, "width: 100px; height: 50px;");
        let page_tail = create_styled_div(&mut doc, "width: 100px; height: 600px;");

        {
            let mut mutator = doc.mutate();
            mutator.append_children(container, &[top_spacer, inner_target, bottom_spacer]);
            mutator.append_children(body, &[container, page_spacer, page_target, page_tail]);
        }
        doc.resolve_at_frame_time();

        assert_eq!(doc.resolved_scroll_padding(html), [60.0, 0.0, 20.0, 0.0]);
        assert_eq!(
            doc.resolved_scroll_padding(container),
            [10.0, 0.0, 30.0, 0.0]
        );

        // Inner scroll_into_view Start: target_y = 180, pad_top = 10 -> scroll_y = 170
        doc.scroll_into_view(
            inner_target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );
        assert_eq!(doc.nodes[container].scroll_offset().y, 170.0);

        // Inner scroll_into_view End: target_end = 220, viewport(200) - pad_bottom(30) = 170 -> scroll_y = 50
        doc.scroll_into_view(
            inner_target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::End,
            ScrollLogicalPosition::Start,
        );
        assert_eq!(doc.nodes[container].scroll_offset().y, 50.0);

        // Inner scroll_into_view Center: 180 - (10 + 200 - 30)/2 + 40/2 = 180 - 90 + 20 = 110
        doc.scroll_into_view(
            inner_target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Center,
            ScrollLogicalPosition::Start,
        );
        assert_eq!(doc.nodes[container].scroll_offset().y, 110.0);

        // Inner scroll_into_view_for_focus (Nearest): reset container scroll to 0,
        // target [180, 220] exceeds optimal bottom 170 -> scroll_y = 50
        doc.scroll_to(container, 0.0, 0.0, ScrollBehavior::Instant);
        assert!(doc.scroll_into_view_for_focus(inner_target));
        assert_eq!(doc.nodes[container].scroll_offset().y, 50.0);

        // Root viewport scroll_into_view Start: page_target_y = 200 + 900 = 1100, pad_top = 60 -> 1040
        doc.scroll_into_view(
            page_target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );
        assert_eq!(doc.viewport_scroll().y, 1040.0);

        // Root viewport scroll_into_view_for_focus (Nearest): reset viewport to 0,
        // target [1100, 1150] exceeds optimal bottom (600 - 20 = 580) -> scroll_y = 1150 - 580 = 570
        doc.scroll_to(html, 0.0, 0.0, ScrollBehavior::Instant);
        assert!(doc.scroll_into_view_for_focus(page_target));
        assert_eq!(doc.viewport_scroll().y, 570.0);
    }

    #[test]
    fn resolved_scroll_padding_non_panicking_on_detached_display_none_and_text_nodes() {
        let (mut doc, body) = make_test_doc();
        let hidden = create_styled_div(
            &mut doc,
            "display: none; width: 200px; height: 200px; scroll-padding: 20%;",
        );
        let hidden_child = create_styled_div(&mut doc, "scroll-padding: 12px;");
        let detached = create_styled_div(&mut doc, "scroll-padding: 12px;");
        let text_node = {
            let mut mutator = doc.mutate();
            let text = mutator.create_text_node("hello");
            mutator.append_children(hidden, &[hidden_child]);
            mutator.append_children(body, &[hidden, text]);
            text
        };
        doc.resolve_at_frame_time();

        assert_eq!(doc.resolved_scroll_padding(detached), [0.0; 4]);
        assert_eq!(doc.resolved_scroll_padding(hidden), [0.0; 4]);
        assert_eq!(doc.resolved_scroll_padding(hidden_child), [0.0; 4]);
        assert_eq!(doc.resolved_scroll_padding(text_node), [0.0; 4]);
    }
}
