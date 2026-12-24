//! An outset box shadow has the shape of the element it falls from, corner
//! for corner. A shadow with no blur and no spread therefore hides behind the
//! element exactly, which is what an elevation of 0 relies on, and an offset
//! one peeks out along the rounded edge it came from.
//!
//! The expected pixels come from Chromium rendering the same boxes.

use anyrender::recording::RenderCommand;
use anyrender::{BoxShadowKind, Scene, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

const W: usize = 120;
const H: usize = 80;

/// A 60x34 box at (20, 20), rounded on its start side like the end segment of
/// a segmented button, styled further by `style`.
fn pixels(style: &str) -> Vec<Vec<[u8; 3]>> {
    let html = format!(
        "<html><body style='margin:0; background:#fff'>\
         <div style='width:60px; height:34px; box-sizing:border-box; background:#fff; \
         border:2px solid #808080; margin:20px; {style}'></div></body></html>"
    );
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            viewport: Some(Viewport::new(W as u32, H as u32, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, &mut doc, 1.0, W as u32, H as u32, 0, 0),
        W as u32,
        H as u32,
    );
    (0..H)
        .map(|y| {
            (0..W)
                .map(|x| {
                    let i = (y * W + x) * 4;
                    [buffer[i], buffer[i + 1], buffer[i + 2]]
                })
                .collect()
        })
        .collect()
}

fn is_red(px: [u8; 3]) -> bool {
    px[0] > 150 && px[1] < 120
}

/// The leftmost red pixel in a row, if any.
fn red_from(rows: &[Vec<[u8; 3]>], y: usize) -> Option<usize> {
    rows[y].iter().position(|&px| is_red(px))
}

#[test]
fn a_shadow_with_no_blur_or_spread_hides_behind_the_element() {
    let rows = pixels("border-radius: 17px 0 0 17px; box-shadow: #d00 0 0 0");

    let leaked: Vec<(usize, usize)> = (0..H)
        .filter_map(|y| red_from(&rows, y).map(|x| (x, y)))
        .collect();
    assert!(
        leaked.is_empty(),
        "the shadow should be invisible, but showed at {leaked:?}"
    );
}

#[test]
fn an_offset_shadow_follows_the_rounded_edge() {
    let rows = pixels("border-radius: 17px 0 0 17px; box-shadow: #d00 -6px 0 0");

    // The rounded start pulls the shadow in towards the middle of the box,
    // where it reaches the full 6px of offset (box left edge 20, mid-height
    // 37). Chromium's arc, to a pixel of antialiasing at the fractional rows.
    for (y, expected) in [(20, 27), (22, 22), (26, 18), (30, 15), (37, 14)] {
        let got = red_from(&rows, y).unwrap_or_else(|| panic!("no shadow in row {y}"));
        assert!(
            got.abs_diff(expected) <= 1,
            "row {y}: shadow starts at {got}, expected about {expected}"
        );
    }
    // and nothing on the square end
    assert!(rows[37][82..].iter().all(|&px| !is_red(px)));
}

#[test]
fn a_blurred_shadow_still_paints_around_the_element() {
    let rows = pixels("border-radius: 8px; box-shadow: #d00 0 0 6px");

    let outside = rows[37][14];
    assert_ne!(
        outside,
        [255, 255, 255],
        "a blurred shadow reaches past the border box"
    );
}

fn transparent_box_doc(body_bg: &str, style: &str) -> HtmlDocument {
    let html = format!(
        "<html><body style='margin:0; background:{body_bg}'>\
         <div style='width:60px; height:34px; box-sizing:border-box; background:transparent; \
         margin:20px; {style}'></div></body></html>"
    );
    let mut doc = HtmlDocument::from_html(
        &html,
        DocumentConfig {
            viewport: Some(Viewport::new(W as u32, H as u32, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    doc
}

fn transparent_box_pixels(body_bg: &str, style: &str) -> Vec<Vec<[u8; 3]>> {
    let mut doc = transparent_box_doc(body_bg, style);
    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, &mut doc, 1.0, W as u32, H as u32, 0, 0),
        W as u32,
        H as u32,
    );
    (0..H)
        .map(|y| {
            (0..W)
                .map(|x| {
                    let i = (y * W + x) * 4;
                    [buffer[i], buffer[i + 1], buffer[i + 2]]
                })
                .collect()
        })
        .collect()
}

fn transparent_box_scene(style: &str) -> Scene {
    let mut doc = transparent_box_doc("#fff", style);
    let mut scene = Scene::new();
    paint_scene(&mut scene, &mut doc, 1.0, W as u32, H as u32, 0, 0);
    scene
}

#[test]
fn stacked_outset_shadows_on_transparent_rounded_box_avoid_corner_darkening() {
    let stacked = transparent_box_pixels(
        "#f0f0f0",
        "border-radius: 8px; box-shadow: 0 0 0 1px #fff, 0 0 0 3px #171717",
    );
    let single_white =
        transparent_box_pixels("#f0f0f0", "border-radius: 8px; box-shadow: 0 0 0 1px #fff");

    // Clean transparent interior
    assert_eq!(stacked[37][50], [240, 240, 240]);

    // Outer dark ring paints outside the 1px white offset ring
    assert_eq!(stacked[37][18], [23, 23, 23]);

    // Along the rounded border-box corner seam (center (28, 28), radius 8), pixels inside
    // and on the inner rounded corner edge must match the single white shadow reference
    // (within 1 LSB of layer-compositing rounding) with zero darkening from the underlying
    // #171717 shadow.
    for y in 20..28 {
        for x in 20..28 {
            let dx = (x as f64 + 0.5) - 28.0;
            let dy = (y as f64 + 0.5) - 28.0;
            if dx.hypot(dy) <= 8.5 {
                let got = stacked[y][x];
                let expected = single_white[y][x];
                for c in 0..3 {
                    assert!(
                        got[c] >= 240,
                        "corner darkening at ({x}, {y}): stacked={got:?}, single_white={expected:?}"
                    );
                    assert!(
                        got[c].abs_diff(expected[c]) <= 1,
                        "corner AA mismatch at ({x}, {y}): stacked={got:?}, single_white={expected:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn transparent_shadow_in_two_shadow_list_emits_no_extra_layer() {
    let scene = transparent_box_scene(
        "border-radius: 8px; box-shadow: 0 0 0 1px transparent, 0 0 0 3px #d00",
    );

    let push_layers = scene
        .commands
        .iter()
        .filter(|c| matches!(c, RenderCommand::PushLayer(_)))
        .count();
    assert_eq!(
        push_layers, 0,
        "transparent shadow should be skipped and emit no PushLayer"
    );

    let box_shadows: Vec<_> = scene
        .commands
        .iter()
        .filter_map(|c| match c {
            RenderCommand::BoxShadow(bs) => Some(bs),
            _ => None,
        })
        .collect();
    assert_eq!(box_shadows.len(), 1);
    assert_eq!(box_shadows[0].kind, BoxShadowKind::Outset);
}

#[test]
fn stacked_outset_shadows_emit_single_isolated_cutout_layer() {
    let scene =
        transparent_box_scene("border-radius: 8px; box-shadow: 0 0 0 1px #fff, 0 0 0 3px #171717");

    let push_indices: Vec<usize> = scene
        .commands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| matches!(c, RenderCommand::PushLayer(_)).then_some(i))
        .collect();
    assert_eq!(
        push_indices.len(),
        1,
        "stacked outset shadows on a transparent box should emit exactly one PushLayer"
    );

    let push_idx = push_indices[0];
    let RenderCommand::PushLayer(layer) = &scene.commands[push_idx] else {
        unreachable!();
    };
    assert_eq!(layer.fill, Default::default());
    assert_eq!(format!("{:?}", layer.fill), "NonZero");
    assert_eq!(layer.blend, Default::default());
    assert!((layer.alpha - 1.0).abs() < 1e-6);
    assert!(layer.filter.is_none());
    assert!(layer.backdrop_filter.is_none());

    let pop_idx = scene.commands[push_idx + 1..]
        .iter()
        .position(|c| matches!(c, RenderCommand::PopLayer))
        .map(|offset| push_idx + 1 + offset)
        .expect("PushLayer must be paired with PopLayer");

    let inner = &scene.commands[push_idx + 1..pop_idx];
    assert_eq!(inner.len(), 2);
    for cmd in inner {
        match cmd {
            RenderCommand::BoxShadow(bs) => {
                assert_eq!(bs.kind, BoxShadowKind::OutsetUnclipped);
            }
            other => {
                panic!("expected OutsetUnclipped BoxShadow inside cutout layer, got {other:?}")
            }
        }
    }
}
