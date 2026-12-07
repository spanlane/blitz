use blitz_traits::node_id::NodeId;
use icu_properties::CodePointMapData;
use icu_properties::props::BidiClass;
use markup5ever::{local_name, ns};
use style_dom::ElementState;

use crate::BaseDocument;
use crate::node::{ElementData, NodeData};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirAttr {
    Ltr,
    Rtl,
    Auto,
}

fn parse_dir_attr(element: &ElementData) -> Option<DirAttr> {
    if element.name.ns != ns!(html) {
        return None;
    }
    let val = element.attr(local_name!("dir"))?;
    if val.eq_ignore_ascii_case("ltr") {
        Some(DirAttr::Ltr)
    } else if val.eq_ignore_ascii_case("rtl") {
        Some(DirAttr::Rtl)
    } else if val.eq_ignore_ascii_case("auto") {
        Some(DirAttr::Auto)
    } else {
        None
    }
}

fn is_auto_dir_form_associated(element: &ElementData) -> bool {
    if element.name.ns != ns!(html) {
        return false;
    }
    if element.name.local == local_name!("textarea") {
        return true;
    }
    if element.name.local != local_name!("input") {
        return false;
    }
    let Some(ty) = element.attr(local_name!("type")) else {
        return true;
    };
    !(ty.eq_ignore_ascii_case("password")
        || ty.eq_ignore_ascii_case("checkbox")
        || ty.eq_ignore_ascii_case("radio")
        || ty.eq_ignore_ascii_case("file")
        || ty.eq_ignore_ascii_case("image")
        || ty.eq_ignore_ascii_case("number")
        || ty.eq_ignore_ascii_case("range")
        || ty.eq_ignore_ascii_case("color")
        || ty.eq_ignore_ascii_case("date")
        || ty.eq_ignore_ascii_case("month")
        || ty.eq_ignore_ascii_case("week")
        || ty.eq_ignore_ascii_case("time")
        || ty.eq_ignore_ascii_case("datetime-local"))
}

fn is_tel_input(element: &ElementData) -> bool {
    element.name.ns == ns!(html)
        && element.name.local == local_name!("input")
        && element
            .attr(local_name!("type"))
            .is_some_and(|ty| ty.eq_ignore_ascii_case("tel"))
}

fn is_bdi(element: &ElementData) -> bool {
    element.name.ns == ns!(html) && element.name.local == local_name!("bdi")
}

fn is_skipped_by_auto_dir(element: &ElementData) -> bool {
    if element.name.ns != ns!(html) {
        return false;
    }
    matches!(
        element.name.local,
        local_name!("bdi") | local_name!("script") | local_name!("style") | local_name!("textarea")
    ) || parse_dir_attr(element).is_some()
}

fn first_strong_direction(text: &str) -> Option<ElementState> {
    let map = CodePointMapData::<BidiClass>::new();
    for ch in text.chars() {
        match map.get(ch) {
            BidiClass::LeftToRight => return Some(ElementState::LTR),
            BidiClass::RightToLeft | BidiClass::ArabicLetter => return Some(ElementState::RTL),
            _ => {}
        }
    }
    None
}

impl ElementData {
    pub(crate) fn init_directionality(&mut self) {
        let dir = match parse_dir_attr(self) {
            Some(DirAttr::Rtl) => ElementState::RTL,
            Some(DirAttr::Auto)
                if self.name.local == local_name!("input") && is_auto_dir_form_associated(self) =>
            {
                self.attr(local_name!("value"))
                    .and_then(first_strong_direction)
                    .unwrap_or(ElementState::LTR)
            }
            _ => ElementState::LTR,
        };
        self.element_state.remove(ElementState::DIR_STATES);
        self.element_state.insert(dir);
    }
}

impl BaseDocument {
    fn parent_directionality(&self, node_id: NodeId) -> ElementState {
        let Some(parent_id) = self.nodes[node_id].parent else {
            return ElementState::LTR;
        };
        let Some(parent_el) = self.nodes[parent_id].element_data() else {
            return ElementState::LTR;
        };
        if parent_el.element_state.contains(ElementState::RTL) {
            ElementState::RTL
        } else {
            ElementState::LTR
        }
    }

    fn auto_directionality(&self, node_id: NodeId) -> ElementState {
        let Some(element) = self.nodes[node_id].element_data() else {
            return ElementState::LTR;
        };

        if is_auto_dir_form_associated(element) {
            if let Some(input_data) = element.text_input_data() {
                return first_strong_direction(input_data.editor.raw_text())
                    .unwrap_or(ElementState::LTR);
            }
            if element.name.local == local_name!("input") {
                return element
                    .attr(local_name!("value"))
                    .and_then(first_strong_direction)
                    .unwrap_or(ElementState::LTR);
            }
            // <textarea> before TextInputData is initialized: scan descendant text nodes.
            let mut stack: Vec<NodeId> =
                self.nodes[node_id].children.iter().rev().copied().collect();
            while let Some(id) = stack.pop() {
                let node = &self.nodes[id];
                if let NodeData::Text(text) = &node.data {
                    if let Some(dir) = first_strong_direction(&text.content) {
                        return dir;
                    }
                } else {
                    stack.extend(node.children.iter().rev().copied());
                }
            }
            return ElementState::LTR;
        }

        let mut stack: Vec<NodeId> = self.nodes[node_id].children.iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            match &node.data {
                NodeData::Text(text) => {
                    if let Some(dir) = first_strong_direction(&text.content) {
                        return dir;
                    }
                }
                NodeData::Element(el) if !is_skipped_by_auto_dir(el) => {
                    stack.extend(node.children.iter().rev().copied());
                }
                _ => {}
            }
        }
        ElementState::LTR
    }

    fn compute_element_directionality(
        &self,
        node_id: NodeId,
        parent_dir: ElementState,
    ) -> ElementState {
        let Some(element) = self.nodes[node_id].element_data() else {
            return parent_dir;
        };

        match parse_dir_attr(element) {
            Some(DirAttr::Ltr) => ElementState::LTR,
            Some(DirAttr::Rtl) => ElementState::RTL,
            Some(DirAttr::Auto) => self.auto_directionality(node_id),
            None => {
                if is_bdi(element) {
                    self.auto_directionality(node_id)
                } else if is_tel_input(element) {
                    ElementState::LTR
                } else {
                    parent_dir
                }
            }
        }
    }

    /// Recompute the directionality of `root_id` and propagate changes to its
    /// descendants, snapshotting styled in-document elements whose `:dir()`
    /// state flips.
    pub(crate) fn update_directionality(&mut self, root_id: NodeId) {
        if !self.nodes[root_id].is_element() {
            return;
        }
        let parent_dir = self.parent_directionality(root_id);
        let tracks_dir_state = self.style_depends_on_state(ElementState::DIR_STATES);
        let mut stack = vec![(root_id, parent_dir)];

        while let Some((node_id, inherited_dir)) = stack.pop() {
            let Some(element) = self.nodes[node_id].element_data() else {
                continue;
            };
            let new_dir = self.compute_element_directionality(node_id, inherited_dir);
            let old_dir = element.element_state & ElementState::DIR_STATES;
            if old_dir == new_dir {
                continue;
            }

            let in_doc = self.nodes[node_id].flags.is_in_document();
            if in_doc && tracks_dir_state {
                self.snapshot_node_state_only(node_id);
            }

            let node = &mut self.nodes[node_id];
            if let Some(el) = node.element_data_mut() {
                el.element_state.remove(ElementState::DIR_STATES);
                el.element_state.insert(new_dir);
            }
            if in_doc && tracks_dir_state {
                node.mark_ancestors_dirty();
            }

            for child_id in node.children.iter().rev().copied() {
                stack.push((child_id, new_dir));
            }
        }
    }

    /// Walk up from `start_id` (inclusive) to find the nearest ancestor whose
    /// auto-directionality could be affected by a mutation inside `start_id`,
    /// and update its directionality if found.
    pub(crate) fn update_ancestor_auto_directionality(&mut self, start_id: NodeId) {
        let mut current = Some(start_id);
        while let Some(node_id) = current {
            let node = &self.nodes[node_id];
            if let Some(element) = node.element_data() {
                if element.name.ns == ns!(html) {
                    let dir_attr = parse_dir_attr(element);
                    if dir_attr == Some(DirAttr::Auto) || (dir_attr.is_none() && is_bdi(element)) {
                        self.update_directionality(node_id);
                        return;
                    }
                    if dir_attr.is_some()
                        || matches!(
                            element.name.local,
                            local_name!("script") | local_name!("style") | local_name!("textarea")
                        )
                    {
                        return;
                    }
                }
            }
            current = node.parent;
        }
    }
}
