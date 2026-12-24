use super::ElementCx;
use super::background::get_cyclic;
use crate::color::{Color, ToColorColor as _};
use anyrender::{BoxShadowKind, NonUniformRoundedRect, PaintScene};
use blitz_dom::CopyStyleGetters;
use kurbo::{Rect, Shape, Vec2};
use peniko::{BlendMode, Fill};
use smallvec::SmallVec;
use style::properties::generated::longhands::background_clip::single_value::computed_value::T as StyloBackgroundClip;
use style::values::computed::BoxShadow;

impl ElementCx<'_, '_> {
    pub(super) fn outset_box_shadow_bounds(&self) -> Option<Rect> {
        let box_shadow = &self.style.get_effects().box_shadow.0;
        if !box_shadow.iter().any(|s| !s.inset) {
            return None;
        }

        let current_color = self.style.clone_color();
        let border_box = self.frame.border_box_shape();
        let mut bounds: Option<Rect> = None;

        for shadow in box_shadow.iter().filter(|s| !s.inset) {
            let shadow_color = shadow
                .base
                .color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();
            if shadow_color.components[3] == 0.0 {
                continue;
            }

            let offset = Vec2::new(
                shadow.base.horizontal.px() as f64,
                shadow.base.vertical.px() as f64,
            ) * self.scale;
            let spread = shadow.spread.px() as f64 * self.scale;
            let std_dev = (shadow.base.blur.px() as f64 * self.scale / 2.0).max(0.0);
            let blur_extent = if std_dev > 0.0 {
                3.0 * std_dev + 1.0
            } else {
                0.0
            };

            let extent =
                (border_box.spread(spread).rect + offset).inflate(blur_extent, blur_extent);
            bounds = Some(bounds.map_or(extent, |acc| acc.union(extent)));
        }

        bounds
    }

    pub(super) fn draw_outset_box_shadow(&self, scene: &mut impl PaintScene) {
        let box_shadow = &self.style.get_effects().box_shadow.0;
        if !box_shadow.iter().any(|s| !s.inset) {
            return;
        }

        let current_color = self.style.clone_color();
        let bg_styles = self.style.get_background();
        let bg_color = bg_styles
            .background_color
            .resolve_to_absolute(&current_color)
            .as_srgb_color();
        // The background color is clipped by the clip of the last background layer
        let layer_count = bg_styles.background_image.0.len();
        let bg_clip = *get_cyclic(&bg_styles.background_clip.0, layer_count - 1);
        let bg_covers_border_box = bg_clip == StyloBackgroundClip::BorderBox;
        // Only paint the shadow outside of the border box if it could otherwise be seen
        // through the element
        let bg_is_opaque = bg_color.components[3] >= 1.0;
        let clip_to_box = !bg_is_opaque
            || !bg_covers_border_box
            || self.context.canvas_background_node_id == Some(self.node.id);

        let border_box = self.frame.border_box_shape();

        // Pre-resolve visible outset shadows in paint order (reverse CSS list order)
        let mut visible: SmallVec<[(Color, Vec2, f64, f64); 4]> = SmallVec::new();
        let mut union_extent: Option<Rect> = None;
        for shadow in box_shadow.iter().filter(|s| !s.inset).rev() {
            let shadow_color: Color = shadow
                .base
                .color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();
            if shadow_color.components[3] == 0.0 {
                continue;
            }

            let offset = Vec2::new(
                shadow.base.horizontal.px() as f64,
                shadow.base.vertical.px() as f64,
            ) * self.scale;
            let spread = shadow.spread.px() as f64 * self.scale;
            // The standard deviation of a CSS shadow's blur is half of its blur radius
            let std_dev = (shadow.base.blur.px() as f64 * self.scale / 2.0).max(0.0);
            let extent =
                (border_box.spread(spread).rect + offset).inflate(3.0 * std_dev, 3.0 * std_dev);
            union_extent = Some(union_extent.map_or(extent, |acc| acc.union(extent)));
            visible.push((shadow_color, offset, spread, std_dev));
        }

        if clip_to_box && visible.len() >= 2 {
            let union_extent = union_extent.expect("visible.len() >= 2");
            if !union_extent.overlaps(border_box.rect) {
                for (shadow_color, offset, spread, std_dev) in visible {
                    scene.draw_box_shadow(
                        self.transform,
                        &border_box,
                        offset,
                        spread,
                        std_dev,
                        shadow_color,
                        BoxShadowKind::OutsetUnclipped,
                    );
                }
            } else {
                // Union with border_box.rect so offset or negative-spread shadows never invert
                // the cutout winding order.
                let outer = union_extent.union(border_box.rect).inflate(1.0, 1.0);
                let mut cutout = outer.to_path(0.1);
                cutout.extend(border_box.to_path(0.1).reverse_subpaths());

                scene.push_layer(
                    Fill::NonZero,
                    BlendMode::default(),
                    1.0,
                    self.transform,
                    &cutout,
                    None,
                    None,
                );
                for (shadow_color, offset, spread, std_dev) in visible {
                    scene.draw_box_shadow(
                        self.transform,
                        &border_box,
                        offset,
                        spread,
                        std_dev,
                        shadow_color,
                        BoxShadowKind::OutsetUnclipped,
                    );
                }
                scene.pop_layer();
            }
        } else {
            let kind = if clip_to_box {
                BoxShadowKind::Outset
            } else {
                BoxShadowKind::OutsetUnclipped
            };
            for (shadow_color, offset, spread, std_dev) in visible {
                scene.draw_box_shadow(
                    self.transform,
                    &border_box,
                    offset,
                    spread,
                    std_dev,
                    shadow_color,
                    kind,
                );
            }
        }
    }

    pub(super) fn draw_inset_box_shadow(&self, scene: &mut impl PaintScene) {
        let box_shadow = &self.style.get_effects().box_shadow.0;
        if !box_shadow.iter().any(|s| s.inset) {
            return;
        }

        let padding_box = self.frame.padding_box_shape();
        for shadow in box_shadow.iter().filter(|s| s.inset).rev() {
            self.draw_box_shadow(scene, shadow, &padding_box, BoxShadowKind::Inset);
        }
    }

    fn draw_box_shadow(
        &self,
        scene: &mut impl PaintScene,
        shadow: &BoxShadow,
        box_shape: &NonUniformRoundedRect,
        kind: BoxShadowKind,
    ) {
        let shadow_color = shadow
            .base
            .color
            .resolve_to_absolute(&self.style.clone_color())
            .as_srgb_color();
        if shadow_color.components[3] == 0.0 {
            return;
        }
        let shadow_color: Color = shadow_color;

        let offset = Vec2::new(
            shadow.base.horizontal.px() as f64,
            shadow.base.vertical.px() as f64,
        ) * self.scale;
        let spread = shadow.spread.px() as f64 * self.scale;
        // The standard deviation of a CSS shadow's blur is half of its blur radius
        let std_dev = shadow.base.blur.px() as f64 * self.scale / 2.0;

        scene.draw_box_shadow(
            self.transform,
            box_shape,
            offset,
            spread,
            std_dev,
            shadow_color,
            kind,
        );
    }
}
