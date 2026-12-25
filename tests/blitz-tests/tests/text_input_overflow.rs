//! Text-entry `<input>` elements and `<textarea>` clip their internal editable
//! contents and clamp single-line `<input>` intrinsic width against inner
//! available space so constrained containers never emit phantom scrollable
//! overflow, while `<textarea cols>` retains its intrinsic width and
//! non-text-entry inputs (such as `checkbox`) retain `overflow: visible`.

use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{CopyStyleGetters, DocumentConfig, ScrollBehavior};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;
use style::values::computed::Overflow;

const BLUE: [u8; 3] = [0, 0, 255];

const TEXT_ENTRY_INPUT_ATTRS: [Option<&str>; 8] = [
    None,
    Some("text"),
    Some("password"),
    Some("email"),
    Some("number"),
    Some("tel"),
    Some("url"),
    Some("search"),
];

fn resolve_doc(html: &str, width: u32, height: u32) -> HtmlDocument {
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    doc
}

fn type_attr_snippet(input_type: Option<&str>) -> String {
    match input_type {
        Some(ty) => format!(r#"type="{ty}""#),
        None => String::new(),
    }
}

#[test]
fn text_entry_inputs_width_100_and_flex_emit_no_phantom_overflow() {
    let long_value = "a_very_long_text_value_that_exceeds_two_hundred_pixels_easily";

    for input_type in TEXT_ENTRY_INPUT_ATTRS {
        let type_attr = type_attr_snippet(input_type);
        let label = input_type.unwrap_or("<omitted>");

        for (case_name, inner_html) in [
            (
                "width-100-border-box",
                format!(
                    r#"<input id="field" {type_attr} value="{long_value}"
                        style="display:block; width:100%; padding:0 8px; border:1px solid #000; box-sizing:border-box;">"#
                ),
            ),
            (
                "flex-1-min-width-0",
                format!(
                    r#"<div style="display:flex; width:100%;">
                        <input id="field" {type_attr} value="{long_value}"
                            style="flex:1; min-width:0; padding:0 8px; border:1px solid #000; box-sizing:border-box;">
                    </div>"#
                ),
            ),
        ] {
            let html = format!(
                r#"<html><body style="margin:0">
                    <div id="scroller" style="width:200px; height:100px; overflow:auto; background:#0000ff;">
                        {inner_html}
                    </div>
                </body></html>"#
            );

            let mut doc = resolve_doc(&html, 200, 100);
            let scroller = doc.query_selector("#scroller").unwrap().expect("#scroller");
            let field = doc.query_selector("#field").unwrap().expect("#field");

            {
                let field_styles = doc.get_node(field).unwrap().primary_styles().unwrap();
                assert_eq!(
                    field_styles.clone_overflow_x(),
                    Overflow::Clip,
                    "expected overflow-x: clip on input type={label} ({case_name})"
                );
                assert_eq!(
                    field_styles.clone_overflow_y(),
                    Overflow::Clip,
                    "expected overflow-y: clip on input type={label} ({case_name})"
                );
            }

            let scroller_node = doc.get_node(scroller).unwrap();
            assert_eq!(
                scroller_node.scroll_width(),
                scroller_node.client_width(),
                "phantom horizontal overflow for input type={label} ({case_name}): scroll_width={} client_width={}",
                scroller_node.scroll_width(),
                scroller_node.client_width(),
            );

            // Attempt to scroll horizontally and verify no horizontal scrollbar thumb is painted.
            doc.scroll_by(scroller, 50.0, 0.0, ScrollBehavior::Instant);
            assert_eq!(
                doc.get_node(scroller).unwrap().scroll_offset().x,
                0.0,
                "scroller moved horizontally for input type={label} ({case_name})"
            );

            let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
                |scene| paint_scene(scene, &mut doc, 1.0, 200, 100, 0, 0),
                200,
                100,
            );
            for x in [10usize, 50, 100, 150, 190] {
                let idx = (97 * 200 + x) * 4;
                let px = [buffer[idx], buffer[idx + 1], buffer[idx + 2]];
                assert_eq!(
                    px, BLUE,
                    "unexpected horizontal scrollbar thumb at x={x} for input type={label} ({case_name})"
                );
            }
        }
    }
}

#[test]
fn constrained_textarea_has_no_phantom_overflow_while_cols_retains_intrinsic_width() {
    let constrained_html = r#"<html><body style="margin:0">
        <div id="scroller" style="width:200px; height:100px; overflow:auto;">
            <textarea id="ta" style="display:block; width:100%; padding:0 8px; border:1px solid #000; box-sizing:border-box;">
                A long line of textarea text that should not cause horizontal overflow on the container.
            </textarea>
        </div>
    </body></html>"#;

    let doc = resolve_doc(constrained_html, 200, 100);
    let scroller = doc.query_selector("#scroller").unwrap().expect("#scroller");
    let ta = doc.query_selector("#ta").unwrap().expect("#ta");

    let ta_styles = doc.get_node(ta).unwrap().primary_styles().unwrap();
    assert_eq!(ta_styles.clone_overflow_x(), Overflow::Clip);
    assert_eq!(ta_styles.clone_overflow_y(), Overflow::Clip);

    let scroller_node = doc.get_node(scroller).unwrap();
    assert_eq!(
        scroller_node.scroll_width(),
        scroller_node.client_width(),
        "constrained textarea produced phantom horizontal overflow"
    );

    let cols_html = r#"<html><body style="margin:0">
        <div style="width:100px;">
            <textarea id="ta-cols" cols="20">abc</textarea>
        </div>
    </body></html>"#;

    let cols_doc = resolve_doc(cols_html, 400, 200);
    let ta_cols = cols_doc
        .query_selector("#ta-cols")
        .unwrap()
        .expect("#ta-cols");
    let width = cols_doc
        .get_node(ta_cols)
        .unwrap()
        .final_layout()
        .size
        .width;
    assert!(
        width > 100.0,
        "expected <textarea cols=\"20\"> to retain intrinsic width > 100px, got {width}"
    );
}

#[test]
fn fixed_height_input_with_larger_font_leaks_neither_horizontal_nor_vertical_overflow() {
    let html = r#"<html><body style="margin:0">
        <div id="scroller" style="width:200px; height:16px; overflow:auto;">
            <input id="field" value="a_very_long_text_value_that_exceeds_two_hundred_pixels_easily"
                style="display:block; width:100%; height:16px; font-size:20px; padding:0; border:0; box-sizing:border-box;">
        </div>
    </body></html>"#;

    let doc = resolve_doc(html, 200, 100);
    let scroller = doc.query_selector("#scroller").unwrap().expect("#scroller");
    let scroller_node = doc.get_node(scroller).unwrap();

    assert_eq!(
        scroller_node.scroll_width(),
        scroller_node.client_width(),
        "fixed-height input leaked horizontal overflow"
    );
    assert_eq!(
        scroller_node.scroll_height(),
        scroller_node.client_height(),
        "fixed-height input leaked vertical overflow"
    );
}

#[test]
fn checkbox_input_retains_overflow_visible() {
    let html = r#"<html><body style="margin:0">
        <input id="cb" type="checkbox">
        <input id="radio" type="radio">
        <input id="range" type="range">
        <input id="file" type="file">
        <input id="color" type="color">
    </body></html>"#;

    let doc = resolve_doc(html, 200, 100);
    for sel in ["#cb", "#radio", "#range", "#file", "#color"] {
        let id = doc.query_selector(sel).unwrap().expect(sel);
        let styles = doc.get_node(id).unwrap().primary_styles().unwrap();
        assert_eq!(
            styles.clone_overflow_x(),
            Overflow::Visible,
            "expected overflow-x: visible on {sel}"
        );
        assert_eq!(
            styles.clone_overflow_y(),
            Overflow::Visible,
            "expected overflow-y: visible on {sel}"
        );
    }
}
