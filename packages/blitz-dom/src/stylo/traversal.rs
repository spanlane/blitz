//! Running Stylo's style traversal over a document.

use blitz_traits::node_id::NodeId;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::StyleThreading;
use crate::document::DocumentFlags;
use crate::layout::counters::element_styles_use_counters;
#[cfg(feature = "svg")]
use crate::layout::damage::CONSTRUCT_BOX;
use crate::node::Node;
#[cfg(feature = "svg")]
use markup5ever::{local_name, ns};
use style::global_style_data::STYLE_THREAD_POOL;
use style::properties::ComputedValues;
use style::selector_parser::RestyleDamage;
use style::{
    Atom,
    context::{
        RegisteredSpeculativePainter, RegisteredSpeculativePainters, SharedStyleContext,
        StyleContext, ThreadLocalStyleContext,
    },
    dom::{TElement, TNode},
    global_style_data::GLOBAL_STYLE_DATA,
    servo_arc::Arc,
    shared_lock::StylesheetGuards,
    stylist::RuleInclusion,
    thread_state::ThreadState,
    traversal::{DomTraversal, recalc_style_at, resolve_style},
    traversal_flags::TraversalFlags,
};

use super::animations::AnimationDriver;
use super::dom::BlitzNode;

/// Serialises `Parallel` style traversals across documents. Stylo's per-worker
/// caches (`StyleSharingCache`, `StyleBloom`) live in native thread-locals that
/// a traversal borrows mutably for its whole duration, so two traversals in
/// flight on the shared pool at once panic with `already mutably borrowed`
/// (<https://github.com/DioxusLabs/blitz/issues/430>).
static PARALLEL_TRAVERSAL_LOCK: Mutex<()> = Mutex::new(());

impl crate::document::BaseDocument {
    pub fn resolve_stylist(&mut self, now: f64) {
        style::thread_state::enter(ThreadState::LAYOUT);

        let guard = self.guard.clone();
        let author = guard.read();
        let ua_or_user = guard.read();
        let guards = StylesheetGuards {
            author: &author,
            ua_or_user: &ua_or_user,
        };

        if let Some(root) = self.nodes[self.root_node_id].first_element_child() {
            self.stylist
                .flush(&guards)
                .process_style(BlitzNode(root), Some(&self.snapshots));
        }

        let deferred_delta = self
            .deferred_animation_anchor_time
            .take()
            .map(|anchor_time| now - anchor_time);

        let mut animation_driver = AnimationDriver::new(now, self.frame_time);
        animation_driver.advance(&self.animations, &mut self.nodes, deferred_delta);

        // `:has()` anchors are found by walking up from the changed elements,
        // which the traversal's snapshot-based invalidation does not do.
        self.invalidate_relative_selectors_for_snapshots();

        // Build the style context used by the style traversal
        let context = SharedStyleContext {
            traversal_flags: TraversalFlags::empty(),
            stylist: &self.stylist,
            options: GLOBAL_STYLE_DATA.options.clone(),
            guards,
            visited_styles_enabled: false,
            animations: self.animations.clone(),
            current_time_for_animations: now,
            snapshot_map: &self.snapshots,
            registered_speculative_painters: &RegisteredPaintersImpl,
        };

        let mut nodes_needing_style_image_flush = Vec::new();
        let mut newly_hidden_nodes = Vec::new();
        if let Some(root) = self.try_root_element() {
            let token = RecalcStyle::pre_traverse(BlitzNode(root), &context);

            if token.should_traverse() {
                // Style the elements, resolving their data
                let mut traverser =
                    RecalcStyle::new(context, self.flags.contains(DocumentFlags::HAS_COUNTERS));
                // `Sequential` bypasses Stylo's global pool. See `StyleThreading`.
                let parallel = matches!(self.style_threading, StyleThreading::Parallel);
                let _traversal_lock = parallel.then(|| {
                    PARALLEL_TRAVERSAL_LOCK
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                });
                let pool_guard = parallel.then(|| STYLE_THREAD_POOL.pool());
                let rayon_pool = pool_guard.as_ref().and_then(|g| g.as_ref());
                style::driver::traverse_dom(&traverser, token, rayon_pool);
                if traverser.has_counter_styles.into_inner() {
                    self.flags
                        .insert(DocumentFlags::HAS_COUNTERS | DocumentFlags::COUNTERS_DIRTY);
                }
                nodes_needing_style_image_flush =
                    std::mem::take(traverser.nodes_needing_style_image_flush.get_mut().unwrap());
                newly_hidden_nodes = traverser.newly_hidden_nodes.into_inner().unwrap();
                #[cfg(feature = "svg")]
                for svg_root_id in traverser.damaged_svg_roots.into_inner().unwrap() {
                    if let Some(node) = self.nodes.get_mut(svg_root_id) {
                        node.insert_damage(CONSTRUCT_BOX);
                    }
                }
            }
        }
        // A subtree that becomes `display: none` skips box construction and the
        // out-of-flow pass. Clear its hoisted lists and box-tree layout state so
        // later passes won't visit boxes that have lost their styles or been removed.
        for node_id in newly_hidden_nodes {
            self.clear_subtree_hoisted_children(node_id);
            self.clear_subtree_layout_state(node_id);
        }
        self.pending_style_image_nodes
            .extend(nodes_needing_style_image_flush);

        for opaque in self.snapshots.keys() {
            let id = NodeId::from_u64(opaque.id() as u64);
            if let Some(node) = self.nodes.get_mut(id) {
                node.set_has_snapshot(false);
            }
        }
        self.snapshots.clear();
        drop(ua_or_user);
        drop(author);

        for event in animation_driver.finish(self) {
            self.queue_event(event);
        }
        let sets = self.animations.sets.read();
        self.has_active_animations = sets.values().any(|state| state.needs_animation_ticks());
        drop(sets);

        // Garbage collect the rule tree if Stylo's free-count heuristic says it is worthwhile.
        //
        // SAFETY: `maybe_gc` must be called on the rule tree's root and only while no other
        // thread is accessing the tree. `root()` returns the root node, the rule tree is owned
        // by this document's `Stylist` (we hold `&mut self`), and `traverse_dom` has returned,
        // so no style traversal threads still hold references into it.
        unsafe { self.stylist.rule_tree().root().maybe_gc() };

        style::thread_state::exit(ThreadState::LAYOUT);
    }

    /// Resolve styles during a non-destructive measurement probe without advancing,
    /// finishing, or committing newly created CSS animations/transitions or emitting
    /// animation events.
    ///
    /// Newly created animations keep `is_new = true` and are re-anchored on the next
    /// [`Self::resolve_frame`] call so idle-gap probes cannot backdate sibling animations.
    pub(crate) fn resolve_stylist_at_frame_time(&mut self, now: f64) {
        use std::sync::atomic::Ordering;
        use style::animation::AnimationState;

        style::thread_state::enter(ThreadState::LAYOUT);

        let guard = self.guard.clone();
        let guards = StylesheetGuards {
            author: &guard.read(),
            ua_or_user: &guard.read(),
        };

        if let Some(root) = self.nodes[self.root_node_id].first_element_child() {
            self.stylist
                .flush(&guards)
                .process_style(BlitzNode(root), Some(&self.snapshots));
        }

        let anchor_time = *self.deferred_animation_anchor_time.get_or_insert(now);

        // Snapshot already-started animations (`is_new == false`) so an in-place
        // `Animation::update_from_other` during a probe resolve cannot clobber
        // `is_new` back to `true` and shift their original start time on the next frame.
        let pre_existing_animations: Vec<(style::animation::AnimationSetKey, Atom)> = {
            let sets = self.animations.sets.read();
            let mut existing = Vec::new();
            for (key, set) in sets.iter() {
                for animation in &set.animations {
                    if !animation.is_new {
                        existing.push((key.clone(), animation.name.clone()));
                    }
                }
            }
            existing
        };

        // `:has()` anchors are found by walking up from the changed elements,
        // which the traversal's snapshot-based invalidation does not do.
        self.invalidate_relative_selectors_for_snapshots();

        let context = SharedStyleContext {
            traversal_flags: TraversalFlags::empty(),
            stylist: &self.stylist,
            options: GLOBAL_STYLE_DATA.options.clone(),
            guards,
            visited_styles_enabled: false,
            animations: self.animations.clone(),
            current_time_for_animations: anchor_time,
            snapshot_map: &self.snapshots,
            registered_speculative_painters: &RegisteredPaintersImpl,
        };

        let mut nodes_needing_style_image_flush = Vec::new();
        let mut newly_hidden_nodes = Vec::new();
        if let Some(root) = self.try_root_element() {
            let token = RecalcStyle::pre_traverse(BlitzNode(root), &context);

            if token.should_traverse() {
                let mut traverser =
                    RecalcStyle::new(context, self.flags.contains(DocumentFlags::HAS_COUNTERS));
                let parallel = matches!(self.style_threading, StyleThreading::Parallel);
                let _traversal_lock = parallel.then(|| {
                    PARALLEL_TRAVERSAL_LOCK
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                });
                let pool_guard = parallel.then(|| STYLE_THREAD_POOL.pool());
                let rayon_pool = pool_guard.as_ref().and_then(|g| g.as_ref());
                style::driver::traverse_dom(&traverser, token, rayon_pool);
                if traverser.has_counter_styles.into_inner() {
                    self.flags
                        .insert(DocumentFlags::HAS_COUNTERS | DocumentFlags::COUNTERS_DIRTY);
                }
                nodes_needing_style_image_flush =
                    std::mem::take(traverser.nodes_needing_style_image_flush.get_mut().unwrap());
                newly_hidden_nodes = traverser.newly_hidden_nodes.into_inner().unwrap();
                #[cfg(feature = "svg")]
                for svg_root_id in traverser.damaged_svg_roots.into_inner().unwrap() {
                    if let Some(node) = self.nodes.get_mut(svg_root_id) {
                        node.insert_damage(CONSTRUCT_BOX);
                    }
                }
            }
        }
        for node_id in newly_hidden_nodes {
            self.clear_subtree_hoisted_children(node_id);
            self.clear_subtree_layout_state(node_id);
        }
        self.pending_style_image_nodes
            .extend(nodes_needing_style_image_flush);

        for opaque in self.snapshots.keys() {
            let id = NodeId::from_u64(opaque.id() as u64);
            if let Some(node) = self.nodes.get_mut(id) {
                node.set_has_snapshot(false);
            }
        }
        self.snapshots.clear();

        // Restore `is_new = false` on pre-existing animations and drop any deferred
        // animations/transitions that were both created and canceled within this pass.
        {
            let mut sets = self.animations.sets.write();
            for (key, name) in &pre_existing_animations {
                if let Some(set) = sets.get_mut(key) {
                    for animation in set.animations.iter_mut() {
                        if animation.name == *name {
                            animation.is_new = false;
                        }
                    }
                }
            }
            for set in sets.values_mut() {
                set.animations
                    .retain(|a| !(a.is_new && a.state == AnimationState::Canceled));
                set.transitions
                    .retain(|t| !(t.is_new && t.state == AnimationState::Canceled));
            }
            let mut emptied = Vec::new();
            sets.retain(|key, state| {
                let keep = !state.is_empty();
                if !keep {
                    emptied.push(key.node);
                }
                keep
            });
            for node in emptied {
                if sets.keys().any(|key| key.node == node) {
                    continue;
                }
                let node_id = NodeId::from_u64(node.id() as u64);
                if let Some(data) = self.nodes.get(node_id).and_then(|node| node.element_data()) {
                    data.may_have_animations.store(false, Ordering::Relaxed);
                }
            }
        }

        // Garbage collect the rule tree if Stylo's free-count heuristic says it is worthwhile.
        //
        // SAFETY: `maybe_gc` must be called on the rule tree's root and only while no other
        // thread is accessing the tree. `root()` returns the root node, the rule tree is owned
        // by this document's `Stylist` (we hold `&mut self`), and `traverse_dom` has returned,
        // so no style traversal threads still hold references into it.
        unsafe { self.stylist.rule_tree().root().maybe_gc() };

        style::thread_state::exit(ThreadState::LAYOUT);
    }

    /// Compute the style of an element which the regular style traversal
    /// skipped because it lives inside a `display: none` subtree.
    ///
    /// The style traversal culls `display: none` subtrees, so such elements
    /// never have styles stored on them, but `getComputedStyle()` must still
    /// return their computed values. This resolves the style on demand
    /// (styling any unstyled ancestors along the way) without storing it on the
    /// node. Returns `None` for non-elements and elements outside the document.
    pub fn resolve_undisplayed_style(&self, node_id: NodeId) -> Option<Arc<ComputedValues>> {
        let node = self.nodes.get(node_id)?;
        if !node.is_element() || !node.flags.is_in_document() {
            return None;
        }

        style::thread_state::enter(ThreadState::LAYOUT);

        let guard = self.guard.clone();
        let guards = StylesheetGuards {
            author: &guard.read(),
            ua_or_user: &guard.read(),
        };
        let shared = SharedStyleContext {
            traversal_flags: TraversalFlags::empty(),
            stylist: &self.stylist,
            options: GLOBAL_STYLE_DATA.options.clone(),
            guards,
            visited_styles_enabled: false,
            animations: self.animations.clone(),
            current_time_for_animations: self.animation_time(),
            snapshot_map: &self.snapshots,
            registered_speculative_painters: &RegisteredPaintersImpl,
        };
        // The thread-local context's sequential task list asserts the LAYOUT state when dropped
        let styles = {
            let mut thread_local = ThreadLocalStyleContext::new();
            let mut context = StyleContext {
                shared: &shared,
                thread_local: &mut thread_local,
            };
            resolve_style(
                &mut context,
                BlitzNode(node),
                RuleInclusion::All,
                None,
                None,
            )
        };

        style::thread_state::exit(ThreadState::LAYOUT);

        Some(styles.primary().clone())
    }
}

/// Handle custom painters like images for layouting
///
/// todo: actually implement this
pub struct RegisteredPaintersImpl;
impl RegisteredSpeculativePainters for RegisteredPaintersImpl {
    fn get(&self, _name: &Atom) -> Option<&dyn RegisteredSpeculativePainter> {
        None
    }
}

pub struct RecalcStyle<'a> {
    context: SharedStyleContext<'a>,
    /// Nodes whose `background-image`/`mask-image` layers need flushing to
    /// dedicated storage on the node (see `flush_image_layers_from_style`)
    /// because their style changed during this traversal.
    nodes_needing_style_image_flush: Mutex<Vec<NodeId>>,
    newly_hidden_nodes: Mutex<Vec<NodeId>>,
    #[cfg(feature = "svg")]
    damaged_svg_roots: Mutex<Vec<NodeId>>,
    has_counter_styles: AtomicBool,
}

impl<'a> RecalcStyle<'a> {
    pub fn new(context: SharedStyleContext<'a>, doc_has_counters: bool) -> Self {
        RecalcStyle {
            context,
            nodes_needing_style_image_flush: Mutex::new(Vec::new()),
            newly_hidden_nodes: Mutex::new(Vec::new()),
            #[cfg(feature = "svg")]
            damaged_svg_roots: Mutex::new(Vec::new()),
            has_counter_styles: AtomicBool::new(doc_has_counters),
        }
    }
}

#[allow(unsafe_code)]
impl<'dom> DomTraversal<BlitzNode<'dom>> for RecalcStyle<'_> {
    fn process_preorder<F: FnMut(BlitzNode<'dom>)>(
        &self,
        context: &mut StyleContext<BlitzNode<'dom>>,
        node: BlitzNode<'dom>,
        note_child: F,
    ) {
        if let Some(el) = node.as_element() {
            // let mut data = el.mutate_data().unwrap();
            let mut data = unsafe { el.ensure_data() };
            let was_displayed =
                data.styles.get_primary().is_some() && !data.styles.is_display_none();
            #[cfg(feature = "svg")]
            let svg_prev_style =
                el.0.element_data()
                    .is_some_and(|e| e.name.ns == ns!(svg))
                    .then(|| data.styles.get_primary().cloned())
                    .flatten();
            recalc_style_at(self, context, el, &mut data, note_child);

            #[cfg(feature = "svg")]
            if let (Some(old_style), Some(new_style)) = (svg_prev_style, data.styles.get_primary())
                && svg_paint_or_color_changed(&old_style, new_style)
                && let Some(svg_root_id) = outermost_svg_ancestor(el.0)
            {
                self.damaged_svg_roots.lock().unwrap().push(svg_root_id);
            }

            if was_displayed && data.styles.is_display_none() {
                self.newly_hidden_nodes.lock().unwrap().push(el.id);
            }
            if !self.has_counter_styles.load(Ordering::Relaxed)
                && element_styles_use_counters(&data.styles)
            {
                self.has_counter_styles.store(true, Ordering::Relaxed);
            }
            sync_pseudo_element_styles(
                el.0,
                &data,
                &self.nodes_needing_style_image_flush,
                &self.newly_hidden_nodes,
            );
            if let Some(style) = data.styles.get_primary() {
                el.record_out_of_flow(style);
            }

            if !data.damage.is_empty() {
                // Mark the ancestor chain so that the damage propagation pass
                // visits this element.
                el.mark_damaged();

                if data
                    .styles
                    .get_primary()
                    .is_some_and(|style| needs_style_image_flush(el.0, style))
                {
                    self.nodes_needing_style_image_flush
                        .lock()
                        .unwrap()
                        .push(el.id);
                }
            }

            // Gets set later on
            el.0.unset_dirty_descendants();
        }
    }

    #[inline]
    fn needs_postorder_traversal() -> bool {
        false
    }

    fn process_postorder(
        &self,
        _style_context: &mut StyleContext<BlitzNode<'dom>>,
        _node: BlitzNode<'dom>,
    ) {
        panic!("this should never be called")
    }

    #[inline]
    fn shared_context(&self) -> &SharedStyleContext<'_> {
        &self.context
    }
}

/// Flush updated pseudo-element (`::before`/`::after`) styles from the owning
/// element's freshly-computed stylo data to the pseudo-element's anonymous node.
///
/// Pseudo-element styles are normally flushed to the pseudo-element's node
/// during box construction (see `flush_pseudo_elements`), but in incremental
/// mode box construction only runs for nodes with construction damage.
/// Pseudo-element style changes which don't require reconstruction (e.g.
/// animations/transitions of repaint- or relayout-only properties) must still
/// be flushed to the pseudo-element's node - along with the damage they imply -
/// so that layout and paint see the new style.
///
/// This runs during the style traversal, immediately after the owning element
/// has been restyled, because that is where the old and new pseudo styles can
/// be diffed precisely (the pseudo node's stored primary style is the "old"
/// style; the owner's just-computed pseudo styles are the "new" ones).
///
/// SAFETY: the style traversal has exclusive access to the tree, and each
/// pseudo-element node is only ever accessed from its owning element's
/// `process_preorder` (pseudo nodes are not part of the DOM child list and are
/// not themselves visited by the traversal), so mutating the pseudo node's
/// stylo data here cannot race with any other traversal thread.
#[allow(unsafe_code)]
fn sync_pseudo_element_styles(
    el: &Node,
    data: &style::data::ElementData,
    nodes_needing_style_image_flush: &Mutex<Vec<NodeId>>,
    newly_hidden_nodes: &Mutex<Vec<NodeId>>,
) {
    let before_node_id = el.before();
    let after_node_id = el.after();
    if before_node_id.is_none() && after_node_id.is_none() {
        return;
    }

    // Note: yes these are kinda backwards (see `flush_pseudo_elements`)
    let pseudos = data.styles.pseudos.as_array();
    let before_style = pseudos[1].clone();
    let after_style = pseudos[0].clone();

    // Creation and removal of pseudo-elements is handled during box construction
    // (Stylo generates construction damage for those cases), so only the case
    // where the pseudo-element both was and remains present is handled here.
    for (pe_node_id, pe_style) in [(before_node_id, before_style), (after_node_id, after_style)] {
        let (Some(pe_node_id), Some(pe_style)) = (pe_node_id, pe_style) else {
            continue;
        };
        let pe_node = el.with(pe_node_id);
        let Some(stylo_data) = pe_node.try_stylo_element_data() else {
            continue;
        };
        let mut pe_data = match unsafe { stylo_data.unsafe_stylo_only_mut() } {
            Some(data) => data,
            None => continue,
        };
        let Some(old_style) = pe_data.styles.primary.clone() else {
            continue;
        };
        if std::ptr::eq(&*old_style, &*pe_style) {
            continue;
        }

        let diff = RestyleDamage::compute_style_difference::<BlitzNode>(&old_style, &pe_style);
        if !old_style.get_box().get_display().is_none()
            && pe_style.get_box().get_display().is_none()
        {
            newly_hidden_nodes.lock().unwrap().push(pe_node_id);
        }
        if !diff.damage.is_empty() {
            pe_data.damage.insert(diff.damage);
            pe_node.mark_damaged();

            if needs_style_image_flush(pe_node, &pe_style) {
                nodes_needing_style_image_flush
                    .lock()
                    .unwrap()
                    .push(pe_node_id);
            }
        }
        pe_node.record_out_of_flow(&pe_style);
        pe_data.styles.primary = Some(pe_style);
        pe_data.set_restyled();
    }
}

/// Whether a node's `background-image`/`mask-image` layers need flushing to
/// dedicated storage on the node: the URLs referenced by the new style differ
/// from the image data currently stored on the node.
fn needs_style_image_flush(node: &Node, style: &ComputedValues) -> bool {
    use crate::node::ImageResourceData;
    use style::url::ComputedUrl;
    use style::values::computed::image::Image;

    fn out_of_sync(style_images: &[Image], stored: &[Option<ImageResourceData>]) -> bool {
        if style_images.len() != stored.len() {
            // Differing lengths only matter if either side references an image
            // (a style list of `none` layers and empty storage are in sync).
            return style_images
                .iter()
                .any(|image| matches!(image, Image::Url(_)))
                || stored.iter().any(Option::is_some);
        }
        std::iter::zip(style_images, stored).any(|(style_image, stored)| {
            match (style_image, stored) {
                (Image::Url(ComputedUrl::Valid(url)), Some(data)) => **url != *data.url,
                (Image::Url(ComputedUrl::Valid(_)), None) => true,
                (_, Some(_)) => true,
                (_, None) => false,
            }
        })
    }

    node.data.downcast_element().is_some_and(|el| {
        out_of_sync(
            &style.get_background().background_image.0,
            &el.background_images,
        ) || out_of_sync(&style.get_svg().mask_image.0, &el.mask_images)
    })
}

#[cfg(feature = "svg")]
fn svg_paint_or_color_changed(old: &ComputedValues, new: &ComputedValues) -> bool {
    if std::ptr::eq(old, new) {
        return false;
    }
    let old_text = old.get_inherited_text();
    let new_text = new.get_inherited_text();
    if !std::ptr::eq(old_text, new_text) && old_text.color != new_text.color {
        return true;
    }
    let old_svg = old.get_inherited_svg();
    let new_svg = new.get_inherited_svg();
    !std::ptr::eq(old_svg, new_svg)
        && (old_svg.fill != new_svg.fill || old_svg.stroke != new_svg.stroke)
}

#[cfg(feature = "svg")]
fn outermost_svg_ancestor(node: &Node) -> Option<NodeId> {
    let tree = node.tree();
    let mut outermost = None;
    let mut current = Some(node);
    while let Some(n) = current {
        if n.element_data()
            .is_some_and(|el| el.name.ns == ns!(svg) && el.name.local == local_name!("svg"))
        {
            outermost = Some(n.id);
        }
        current = n.parent.map(|parent_id| &tree[parent_id]);
    }
    outermost
}
