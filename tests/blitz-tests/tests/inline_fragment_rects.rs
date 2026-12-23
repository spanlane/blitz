//! `BaseDocument::node_client_rects` must return one rect per line-box
//! fragment for non-atomic inline elements (which have no Taffy layout box of
//! their own), and `get_client_bounding_rect` must return the union of those
//! fragments instead of a zero-sized rect.

use blitz_dom::{BaseDocument, DocumentConfig, NodeId};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

const HTML: &str = r#"<!DOCTYPE html>
<html><head><style>
    body { margin: 0; font-size: 16px; line-height: 20px; }
    #para { width: 100px; }
    #box { display: inline-block; width: 30px; height: 10px; }
</style></head>
<body>
<p id="para">aaaa aaaa <span id="wrapped">bbbb bbbb <b id="nested">cccc</b> <span id="box"></span> bbbb</span> aaaa</p>
</body></html>
"#;

fn make_doc() -> HtmlDocument {
    let mut doc = HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    doc
}

fn node(doc: &BaseDocument, selector: &str) -> NodeId {
    doc.query_selector(selector).unwrap().unwrap()
}

#[test]
fn wrapped_span_has_one_rect_per_line() {
    let doc = make_doc();
    let span = node(&doc, "#wrapped");

    let rects = doc.node_client_rects(span);
    assert!(
        rects.len() >= 2,
        "span wrapped across a 100px-wide paragraph should fragment, got {rects:?}"
    );
    for rect in &rects {
        assert!(rect.width > 0.0, "fragment has zero width: {rect:?}");
        assert!(rect.height > 0.0, "fragment has zero height: {rect:?}");
    }
    // Fragments are on distinct line boxes, in document order
    for pair in rects.windows(2) {
        assert!(
            pair[1].y > pair[0].y,
            "fragments should be on successive lines: {rects:?}"
        );
    }
}

#[test]
fn bounding_rect_is_union_of_fragments() {
    let doc = make_doc();
    let span = node(&doc, "#wrapped");

    let rects = doc.node_client_rects(span);
    let bounding = doc.get_client_bounding_rect(span).unwrap();

    assert!(bounding.width > 0.0);
    assert!(bounding.height > 0.0);
    for rect in &rects {
        assert!(rect.x >= bounding.x - 0.01);
        assert!(rect.y >= bounding.y - 0.01);
        assert!(rect.x + rect.width <= bounding.x + bounding.width + 0.01);
        assert!(rect.y + rect.height <= bounding.y + bounding.height + 0.01);
    }
}

#[test]
fn fragments_include_nested_inline_and_atomic_children() {
    let doc = make_doc();
    let span = node(&doc, "#wrapped");
    let nested = node(&doc, "#nested");
    let atomic = node(&doc, "#box");

    let span_bounding = doc.get_client_bounding_rect(span).unwrap();

    // The nested <b> is itself a non-atomic inline: it gets fragment rects
    // that lie within the outer span's bounding rect
    let nested_rects = doc.node_client_rects(nested);
    assert!(!nested_rects.is_empty());
    for rect in &nested_rects {
        assert!(rect.x >= span_bounding.x - 0.01);
        assert!(rect.x + rect.width <= span_bounding.x + span_bounding.width + 0.01);
    }

    // The atomic inline-block has its own layout box (single rect) and is
    // included in the span's fragments
    let atomic_rects = doc.node_client_rects(atomic);
    assert_eq!(atomic_rects.len(), 1);
    let atomic_rect = &atomic_rects[0];
    assert_eq!(atomic_rect.width, 30.0);
    assert_eq!(atomic_rect.height, 10.0);
    assert!(atomic_rect.x >= span_bounding.x - 0.01);
    assert!(atomic_rect.x + atomic_rect.width <= span_bounding.x + span_bounding.width + 0.01);
    assert!(atomic_rect.y + atomic_rect.height <= span_bounding.y + span_bounding.height + 0.01);
}

#[test]
fn block_elements_return_single_rect() {
    let doc = make_doc();
    let para = node(&doc, "#para");

    let rects = doc.node_client_rects(para);
    assert_eq!(rects.len(), 1);
    let bounding = doc.get_client_bounding_rect(para).unwrap();
    assert_eq!(rects[0].x, bounding.x);
    assert_eq!(rects[0].y, bounding.y);
    assert_eq!(rects[0].width, bounding.width);
    assert_eq!(rects[0].height, bounding.height);
    assert_eq!(bounding.width, 100.0);
}

#[test]
fn offset_sizes_use_unrounded_border_box() {
    for writing_mode in ["horizontal-tb", "vertical-lr", "vertical-rl"] {
        let html = format!(
            r#"<!DOCTYPE html><style>
                body {{ margin: 0; writing-mode: {writing_mode}; }}
                #box {{ margin: 0.5px; width: 12.5px; height: 10.5px; }}
            </style><div id="box"></div>"#
        );
        let mut doc = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
                html_parser_provider: Some(Arc::new(HtmlProvider) as _),
                ..Default::default()
            },
        );
        doc.resolve_at_time_origin();
        let box_id = node(&doc, "#box");
        let rect = doc.offset_rect(box_id).unwrap();
        assert_eq!(rect.width, 12.5, "{writing_mode}");
        assert_eq!(rect.height, 10.5, "{writing_mode}");
        assert_eq!(rect.width.round(), 13.0, "{writing_mode}");
        assert_eq!(rect.height.round(), 11.0, "{writing_mode}");
    }
}

#[test]
fn transformed_inline_bounds_and_untransformed_offset_rect() {
    let html = r##"<!DOCTYPE html>
    <html><head><style>
        body { margin: 0; font-size: 16px; line-height: 20px; }
        #wrap { margin-left: 10px; margin-top: 20px; transform: translate(100px, 50px); }
        #p { margin: 0; }
    </style></head>
    <body>
        <div id="wrap"><p id="p">hello <a id="link" href="#">world</a></p></div>
    </body></html>"##;

    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();

    let link = node(&doc, "#link");
    let bounding = doc.bounding_client_rect(link).unwrap();
    let page_rect = doc.transformed_border_box_in_page(link).unwrap();
    let client_rects = doc.node_client_rects(link);
    let offset = doc.offset_rect(link).unwrap();

    assert!(
        bounding.width > 0.0,
        "inline link must have non-zero width: {bounding:?}"
    );
    assert!(
        bounding.height > 0.0,
        "inline link must have non-zero height: {bounding:?}"
    );
    assert!(
        bounding.x >= 110.0,
        "bounding_client_rect must include ancestor translate(100px, 50px): {bounding:?}"
    );
    assert!(
        (bounding.y - 70.0).abs() < 1.0,
        "bounding_client_rect y must be margin(20)+translate(50)=70: {bounding:?}"
    );
    assert_eq!(page_rect, bounding);

    assert!(!client_rects.is_empty());
    let union = client_rects
        .into_iter()
        .reduce(blitz_dom::BoundingRect::union)
        .unwrap();
    assert!((union.x - bounding.x).abs() < 0.01);
    assert!((union.y - bounding.y).abs() < 0.01);
    assert!((union.width - bounding.width).abs() < 0.01);
    assert!((union.height - bounding.height).abs() < 0.01);

    // Per CSSOM View, offset_rect remains untransformed.
    assert!(
        offset.x < 100.0,
        "offset_rect must remain untransformed: {offset:?}"
    );
    assert!(
        (offset.y - 20.0).abs() < 1.0,
        "offset_rect y must remain untransformed (20px, not 70px): {offset:?}"
    );
}

#[test]
fn empty_inline_span_returns_fallback_at_transformed_inline_root_origin() {
    let html = r#"<!DOCTYPE html>
    <html><head><style>
        body { margin: 0; }
        #wrap { margin-left: 30px; margin-top: 40px; transform: translate(20px, 10px); }
        #p { margin: 0; padding: 5px 8px; }
    </style></head>
    <body>
        <div id="wrap"><p id="p"><span id="empty"></span></p></div>
    </body></html>"#;

    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();

    let empty = node(&doc, "#empty");
    let bounding = doc.bounding_client_rect(empty).unwrap();
    assert_eq!(bounding.width, 0.0);
    assert_eq!(bounding.height, 0.0);
    assert!(
        (bounding.x - 58.0).abs() < 0.01,
        "expected empty inline x=30+20+8=58, got {bounding:?}"
    );
    assert!(
        (bounding.y - 55.0).abs() < 0.01,
        "expected empty inline y=40+10+5=55, got {bounding:?}"
    );

    let client_rects = doc.node_client_rects(empty);
    assert_eq!(client_rects.len(), 1);
    assert_eq!(client_rects[0], bounding);
}
