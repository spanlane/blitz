//! Tests for hoisted stacking-context child containing-block clip replay (D5a)
//! and `contain: paint` stacking-context creation (D5b).

use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

fn render_rgb(html: &str, width: u32, height: u32) -> Vec<u8> {
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, &mut doc, 1.0, width, height, 0, 0),
        width,
        height,
    )
}

fn pixel(buf: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let idx = ((y * width + x) * 4) as usize;
    [buf[idx], buf[idx + 1], buf[idx + 2]]
}

#[test]
fn hoisted_abspos_clipped_to_cb_overflow_hidden_and_border_radius() {
    let html = r#"<!DOCTYPE html>
    <html><body style="margin:0; background:#ffffff;">
        <div style="position:relative; margin:20px; width:100px; height:100px; overflow:hidden; border-radius:30px; background:#0000ff;">
            <div style="position:absolute; left:-20px; top:-20px; width:160px; height:160px; z-index:30; background:#ff0000;"></div>
        </div>
    </body></html>"#;

    let buf = render_rgb(html, 160, 160);

    // Inside the rounded container: hoisted z-index:30 red child is visible.
    assert_eq!(pixel(&buf, 160, 70, 70), [255, 0, 0]);
    // Outside the container bounds: clipped away to white background.
    assert_eq!(pixel(&buf, 160, 10, 70), [255, 255, 255]);
    assert_eq!(pixel(&buf, 160, 130, 70), [255, 255, 255]);
    assert_eq!(pixel(&buf, 160, 70, 10), [255, 255, 255]);
    assert_eq!(pixel(&buf, 160, 70, 130), [255, 255, 255]);
    // Corner inside the rectangular bounding box (20..120, 20..120) but outside the
    // 30px border-radius arc must also be clipped to white.
    assert_eq!(pixel(&buf, 160, 22, 22), [255, 255, 255]);
    assert_eq!(pixel(&buf, 160, 117, 22), [255, 255, 255]);
    assert_eq!(pixel(&buf, 160, 22, 117), [255, 255, 255]);
    assert_eq!(pixel(&buf, 160, 117, 117), [255, 255, 255]);
}

#[test]
fn hoisted_abspos_escapes_non_cb_overflow_hidden_wrapper() {
    let html = r#"<!DOCTYPE html>
    <html><body style="margin:0; background:#ffffff;">
        <div style="position:relative; margin:10px; width:120px; height:120px;">
            <div style="width:40px; height:40px; overflow:hidden;">
                <div style="position:absolute; left:60px; top:10px; width:40px; height:40px; z-index:30; background:#ff0000;"></div>
            </div>
        </div>
    </body></html>"#;

    let buf = render_rgb(html, 160, 160);

    // Containing block is the outer position:relative div (at 10,10); the non-CB
    // overflow:hidden wrapper (40x40) must NOT clip the hoisted abspos child at (70..110, 20..60).
    assert_eq!(pixel(&buf, 160, 90, 40), [255, 0, 0]);
}

#[test]
fn hoisted_child_one_axis_overflow_clip() {
    let html = r#"<!DOCTYPE html>
    <html><body style="margin:0; background:#ffffff;">
        <div style="position:relative; margin:30px; width:60px; height:60px; overflow-x:clip; overflow-y:visible;">
            <div style="position:absolute; left:-20px; top:-20px; width:100px; height:100px; z-index:30; background:#00aa00;"></div>
        </div>
    </body></html>"#;

    let buf = render_rgb(html, 140, 140);

    // Center inside container: green.
    assert_eq!(pixel(&buf, 140, 60, 60), [0, 170, 0]);
    // Overflowing X outside [30, 90]: clipped to white.
    assert_eq!(pixel(&buf, 140, 15, 60), [255, 255, 255]);
    assert_eq!(pixel(&buf, 140, 105, 60), [255, 255, 255]);
    // Overflowing Y outside [30, 90] within X=[30, 90]: visible (green).
    assert_eq!(pixel(&buf, 140, 60, 15), [0, 170, 0]);
    assert_eq!(pixel(&buf, 140, 60, 105), [0, 170, 0]);
}

#[test]
fn contain_paint_traps_negative_and_positive_z_index_descendants() {
    // 1. Negative z-index descendant paints above the `contain: paint` container's
    // own background rather than escaping behind it.
    let neg_z_html = r#"<!DOCTYPE html>
    <html><body style="margin:0; background:#ffffff;">
        <div id="sc" style="width:100px; height:100px; background:#0000ff; contain:paint;">
            <div style="position:relative; z-index:-1; width:100px; height:100px; background:#ff0000;"></div>
        </div>
    </body></html>"#;
    let neg_buf = render_rgb(neg_z_html, 100, 100);
    assert_eq!(
        pixel(&neg_buf, 100, 50, 50),
        [255, 0, 0],
        "contain:paint stacking context must keep z-index:-1 child above its own background"
    );

    // 2. Positive z-index descendant is trapped inside `contain: paint` and cannot
    // paint above a later sibling with lower z-index in the enclosing stacking context.
    let pos_z_html = r#"<!DOCTYPE html>
    <html><body style="margin:0; background:#ffffff;">
        <div style="position:relative; width:100px; height:100px;">
            <div id="sc" style="position:absolute; inset:0; contain:paint;">
                <div style="position:relative; z-index:100; width:100px; height:100px; background:#ff0000;"></div>
            </div>
            <div style="position:absolute; inset:0; z-index:1; background:#0000ff;"></div>
        </div>
    </body></html>"#;
    let pos_buf = render_rgb(pos_z_html, 100, 100);
    assert_eq!(
        pixel(&pos_buf, 100, 50, 50),
        [0, 0, 255],
        "contain:paint stacking context must trap z-index:100 child below later z-index:1 sibling"
    );

    // 3. Verify `is_stacking_context_root` directly: applies to blocks, not non-atomic inlines.
    let mut doc = HtmlDocument::from_html(
        r#"<!DOCTYPE html><html><body>
            <div id="blk" style="contain:paint;"></div>
            <span id="inl" style="contain:paint;">hi</span>
        </body></html>"#,
        DocumentConfig {
            viewport: Some(Viewport::new(200, 200, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    let blk = doc.query_selector("#blk").unwrap().unwrap();
    let inl = doc.query_selector("#inl").unwrap().unwrap();
    assert!(doc.get_node(blk).unwrap().is_stacking_context_root(false));
    assert!(!doc.get_node(inl).unwrap().is_stacking_context_root(false));
}
