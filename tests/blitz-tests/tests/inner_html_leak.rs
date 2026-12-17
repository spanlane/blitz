//! Repeated `set_inner_html` calls must not leak parser fragment roots.

use blitz_dom::DocumentConfig;
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

const HTML: &str = r#"<html><body><div id="target"></div></body></html>"#;
const INNER_HTML: &str = r#"<span>one</span><span>two</span>"#;

fn assert_inner_html_does_not_leak(incremental: bool) {
    let mut doc = HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.set_incremental_layout(incremental);

    let target_id = doc
        .query_selector("#target")
        .unwrap()
        .expect("#target not found");

    doc.mutate().set_inner_html(target_id, INNER_HTML);
    let first_len = doc.tree().len();

    let target = doc.get_node(target_id).expect("target was removed");
    assert_eq!(target.children.len(), 2);
    assert_eq!(target.text_content(), "onetwo");

    for _ in 0..20 {
        doc.mutate().set_inner_html(target_id, INNER_HTML);
    }

    assert_eq!(
        doc.tree().len(),
        first_len,
        "repeated set_inner_html leaked nodes with incremental layout {incremental}"
    );
}

#[test]
fn repeated_set_inner_html_does_not_leak() {
    assert_inner_html_does_not_leak(false);
    assert_inner_html_does_not_leak(true);
}

#[test]
fn set_inner_html_on_detached_element_stays_out_of_document() {
    let mut doc = HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();

    let detached = {
        let mut mutr = doc.mutate();
        let detached = mutr.create_element(blitz_dom::qual_name!("div", html), Vec::new());
        mutr.set_inner_html(detached, r#"<span id="inner">hi</span>"#);
        detached
    };

    let child_id = doc.get_node(detached).unwrap().children[0];
    assert!(
        !doc.get_node(child_id).unwrap().flags.is_in_document(),
        "parsed children under a detached element must remain out of document until attached"
    );
    assert_eq!(
        doc.query_selector("#inner").unwrap(),
        None,
        "detached innerHTML element id must not be in live document"
    );
    doc.resolve_at_time_origin();
    assert!(
        doc.get_node(child_id).unwrap().primary_styles().is_none(),
        "detached innerHTML children must remain unstyled until attached"
    );

    let target_id = doc.query_selector("#target").unwrap().unwrap();
    {
        let mut mutr = doc.mutate();
        mutr.append_children(target_id, &[detached]);
    }
    doc.resolve_at_time_origin();
    assert!(doc.get_node(child_id).unwrap().flags.is_in_document());
    assert!(doc.get_node(child_id).unwrap().primary_styles().is_some());
    assert_eq!(doc.query_selector("#inner").unwrap(), Some(child_id));
}

#[test]
fn set_inner_html_triggers_has_selector_invalidation() {
    let html = r#"<html><head><style>
        #host { width: 100px; height: 20px; }
        #host:has(> .hit) { height: 60px; }
    </style></head><body><div id="host"></div></body></html>"#;
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();

    let host_id = doc.query_selector("#host").unwrap().unwrap();
    assert_eq!(
        doc.get_node(host_id).unwrap().final_layout().size.height,
        20.0
    );

    doc.mutate()
        .set_inner_html(host_id, r#"<span class="hit">matched</span>"#);
    doc.resolve_at_time_origin();
    assert_eq!(
        doc.get_node(host_id).unwrap().final_layout().size.height,
        60.0
    );

    doc.mutate().set_inner_html(host_id, "");
    doc.resolve_at_time_origin();
    assert_eq!(
        doc.get_node(host_id).unwrap().final_layout().size.height,
        20.0
    );
}
