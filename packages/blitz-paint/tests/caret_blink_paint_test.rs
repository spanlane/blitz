//! Paint-level tests verifying text input caret blink gating, non-collapsed range selection
//! caret suppression, and window focus gating in `blitz-paint`.

use std::sync::Arc;

use anyrender::{PaintRef, PaintScene, RenderContext};
use blitz_dom::{DocumentConfig, NodeId};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use kurbo::{Affine, Rect, Shape, Stroke};
use peniko::{BlendMode, Color, Fill, FontData, ImageBrushRef, StyleRef};

const CARET_COLOR: Color = Color::from_rgb8(255, 0, 128);
const SELECTION_COLOR: Color = Color::from_rgb8(180, 213, 255);

#[derive(Default)]
struct FillRecorder {
    solid_fills: Vec<(Color, Rect)>,
}

impl RenderContext for FillRecorder {}

impl PaintScene for FillRecorder {
    fn reset(&mut self) {
        self.solid_fills.clear();
    }

    fn push_layer(
        &mut self,
        _fill: Fill,
        _blend: impl Into<BlendMode>,
        _alpha: f32,
        _transform: Affine,
        _clip: &impl Shape,
        _filter: Option<Arc<anyrender::Filter>>,
        _backdrop_filter: Option<Arc<anyrender::Filter>>,
    ) {
    }

    fn push_clip_layer(&mut self, _fill: Fill, _transform: Affine, _clip: &impl Shape) {}

    fn push_mask_layer(
        &mut self,
        _fill: Fill,
        _mode: anyrender::MaskMode,
        _transform: Affine,
        _mask: &impl Shape,
    ) {
    }

    fn pop_layer(&mut self) {}

    fn stroke<'a>(
        &mut self,
        _style: &Stroke,
        _transform: Affine,
        _brush: impl Into<PaintRef<'a>>,
        _brush_transform: Option<Affine>,
        _shape: &impl Shape,
        _anti_aliasing: anyrender::AntiAliasing,
    ) {
    }

    fn fill<'a>(
        &mut self,
        _style: Fill,
        _transform: Affine,
        brush: impl Into<PaintRef<'a>>,
        _brush_transform: Option<Affine>,
        shape: &impl Shape,
        _anti_aliasing: anyrender::AntiAliasing,
    ) {
        if let PaintRef::Solid(color) = brush.into() {
            self.solid_fills.push((color, shape.bounding_box()));
        }
    }

    fn draw_glyphs<'a, 's: 'a>(
        &'s mut self,
        _font: &'a FontData,
        _font_size: f32,
        _hint: anyrender::GlyphPixelSnap,
        _normalized_coords: &'a [anyrender::NormalizedCoord],
        _embolden: kurbo::Vec2,
        _style: impl Into<StyleRef<'a>>,
        _brush: impl Into<PaintRef<'a>>,
        _brush_alpha: f32,
        _transform: Affine,
        _glyph_transform: Option<Affine>,
        _glyphs: impl Iterator<Item = anyrender::Glyph> + Clone,
        _anti_aliasing: anyrender::AntiAliasing,
    ) {
    }

    fn draw_box_shadow(
        &mut self,
        _transform: Affine,
        _box_shape: &anyrender::NonUniformRoundedRect,
        _offset: kurbo::Vec2,
        _spread: f64,
        _std_dev: f64,
        _brush: Color,
        _kind: anyrender::BoxShadowKind,
    ) {
    }

    fn draw_image(&mut self, _image: ImageBrushRef<'_>, _transform: Affine) {}
}

fn count_color_fills(doc: &mut HtmlDocument, target: Color) -> usize {
    let mut recorder = FillRecorder::default();
    paint_scene(&mut recorder, doc, 1.0, 400, 200, 0, 0);
    recorder
        .solid_fills
        .iter()
        .filter(|(color, _)| *color == target)
        .count()
}

fn make_input_doc() -> (HtmlDocument, NodeId) {
    let html = r#"<!doctype html>
<html>
  <body style="margin: 0; background: rgb(255, 255, 255);">
    <input
      id="target"
      type="text"
      value="&#x2022;&#x2022;&#x2022;&#x2022;"
      style="width: 240px; height: 32px; color: rgb(0, 0, 0); background: rgb(255, 255, 255); border: none; caret-color: rgb(255, 0, 128);"
    />
  </body>
</html>"#;
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            font_ctx: Some(blitz_dom::build_single_font_ctx(blitz_dom::BULLET_FONT)),
            viewport: Some(Viewport::new(400, 200, 1.0, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
        std::time::Duration::from_secs_f64(0.0),
    ));
    let input_id = doc.get_element_by_id("target").expect("input element");
    (doc, input_id)
}

#[test]
fn paint_gates_caret_on_blink_phase_range_selection_and_window_focus() {
    let (mut doc, input_id) = make_input_doc();

    // Unfocused input paints neither caret nor selection.
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 0);
    assert_eq!(count_color_fills(&mut doc, SELECTION_COLOR), 0);

    // Focused input at t=0.0 paints the caret bar with `caret-color` and no selection fill.
    assert!(doc.set_focus_to(input_id));
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
        std::time::Duration::from_secs_f64(0.0),
    ));
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 1);
    assert_eq!(count_color_fills(&mut doc, SELECTION_COLOR), 0);

    // At t=0.53 (blinked off), caret bar is omitted.
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
        std::time::Duration::from_secs_f64(0.53),
    ));
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 0);

    // At t=1.06 (blinked back on), caret bar is painted again.
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
        std::time::Duration::from_secs_f64(1.06),
    ));
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 1);

    // Non-collapsed range selection paints selection fill WITHOUT a caret bar.
    doc.with_text_input(input_id, |mut driver| {
        driver.select_all();
    });
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
        std::time::Duration::from_secs_f64(1.06),
    ));
    assert_eq!(
        count_color_fills(&mut doc, CARET_COLOR),
        0,
        "non-collapsed selection must suppress caret bar"
    );
    assert!(
        count_color_fills(&mut doc, SELECTION_COLOR) >= 1,
        "non-collapsed selection must still paint selection highlight"
    );

    // Collapsing selection restores the caret bar and clears selection highlight.
    doc.with_text_input(input_id, |mut driver| {
        driver.collapse_selection();
    });
    doc.resolve_frame(blitz_traits::time::Timestamp::from_duration(
        std::time::Duration::from_secs_f64(1.20),
    ));
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 1);
    assert_eq!(count_color_fills(&mut doc, SELECTION_COLOR), 0);

    // Window blur hides the caret bar while keeping the element focused; regain restores it.
    doc.set_window_focused(false);
    assert_eq!(doc.get_focussed_node_id(), Some(input_id));
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 0);

    doc.set_window_focused(true);
    assert_eq!(count_color_fills(&mut doc, CARET_COLOR), 1);
}
