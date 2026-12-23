//! Phase 1 `<fieldset>` anonymous fieldset-content box layout & invalidation tests (D7).

use blitz_dom::{BaseDocument, DocumentConfig, NodeId, qual_name};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

fn make_doc(html: &str) -> HtmlDocument {
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 400, 1.0, ColorScheme::Light)),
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
fn fieldset_flex_col_gap_excludes_rendered_legend() {
    let doc = make_doc(
        r#"<!DOCTYPE html>
        <html><body style="margin:0;">
            <fieldset id="fs" style="display:flex; flex-direction:column; gap:16px; padding:12px; border:2px solid black; margin:0;">
                <legend id="leg" style="height:20px; padding:0; margin:0;">Title</legend>
                <div id="a" style="height:30px;">A</div>
                <div id="b" style="height:30px;">B</div>
            </fieldset>
        </body></html>"#,
    );

    let fs = node(&doc, "#fs");
    let leg = node(&doc, "#leg");
    let a = node(&doc, "#a");
    let b = node(&doc, "#b");

    // Anonymous fieldset-content box must never be inserted as a real DOM child.
    let element_children: Vec<NodeId> = doc
        .get_node(fs)
        .unwrap()
        .children
        .iter()
        .copied()
        .filter(|&id| doc.get_node(id).unwrap().is_element())
        .collect();
    assert_eq!(element_children, vec![leg, a, b]);

    let leg_rect = doc.bounding_client_rect(leg).unwrap();
    let a_rect = doc.bounding_client_rect(a).unwrap();
    let b_rect = doc.bounding_client_rect(b).unwrap();

    // Gap between A and B must be 16px (flex gap forwarded to anonymous fieldset-content box).
    let ab_gap = b_rect.y - (a_rect.y + a_rect.height);
    assert!(
        (ab_gap - 16.0).abs() < 0.5,
        "expected 16px gap between A and B, got {ab_gap} (a={a_rect:?}, b={b_rect:?})"
    );

    // Distance between rendered <legend> and A must be only the 12px top padding of the
    // anonymous fieldset-content box, NOT 12px + 16px flex gap.
    let leg_to_a = a_rect.y - (leg_rect.y + leg_rect.height);
    assert!(
        (leg_to_a - 12.0).abs() < 0.5,
        "expected 12px padding (0 flex gap) between legend and A, got {leg_to_a} (leg={leg_rect:?}, a={a_rect:?})"
    );
}

#[test]
fn fieldset_dynamic_gap_update_and_legend_position_toggle() {
    let mut doc = make_doc(
        r#"<!DOCTYPE html>
        <html><body style="margin:0;">
            <fieldset id="fs" style="display:flex; flex-direction:column; gap:16px; padding:0; border:0; margin:0;">
                <legend id="leg" style="height:20px; padding:0; margin:0;">Title</legend>
                <div id="a" style="height:30px;">A</div>
                <div id="b" style="height:30px;">B</div>
            </fieldset>
        </body></html>"#,
    );

    let fs = node(&doc, "#fs");
    let leg = node(&doc, "#leg");
    let a = node(&doc, "#a");
    let b = node(&doc, "#b");

    // Initial layout: leg at y=0..20, A at y=20..50 (0 gap), B at y=66..96 (16px gap).
    let leg_rect = doc.bounding_client_rect(leg).unwrap();
    let a_rect = doc.bounding_client_rect(a).unwrap();
    let b_rect = doc.bounding_client_rect(b).unwrap();
    assert!((a_rect.y - (leg_rect.y + leg_rect.height)).abs() < 0.5);
    assert!((b_rect.y - (a_rect.y + a_rect.height) - 16.0).abs() < 0.5);

    // 1. Dynamically update fieldset gap from 16px to 32px without reconstructing DOM.
    doc.mutate().set_attribute(
        fs,
        qual_name!("style"),
        "display:flex; flex-direction:column; gap:32px; padding:0; border:0; margin:0;",
    );
    doc.resolve_at_time_origin();

    let leg_rect = doc.bounding_client_rect(leg).unwrap();
    let a_rect = doc.bounding_client_rect(a).unwrap();
    let b_rect = doc.bounding_client_rect(b).unwrap();
    assert!(
        (a_rect.y - (leg_rect.y + leg_rect.height)).abs() < 0.5,
        "legend-to-A gap must stay 0 after gap update"
    );
    assert!(
        (b_rect.y - (a_rect.y + a_rect.height) - 32.0).abs() < 0.5,
        "A-to-B gap must update to 32px, got {} (a={a_rect:?}, b={b_rect:?})",
        b_rect.y - (a_rect.y + a_rect.height)
    );

    // 2. Dynamically toggle <legend> to position:absolute: it is no longer the rendered
    // legend, so A moves up to y=0 while keeping 32px gap to B.
    doc.mutate().set_attribute(
        leg,
        qual_name!("style"),
        "position:absolute; height:20px; padding:0; margin:0;",
    );
    doc.resolve_at_time_origin();

    let a_rect = doc.bounding_client_rect(a).unwrap();
    let b_rect = doc.bounding_client_rect(b).unwrap();
    assert!(
        a_rect.y.abs() < 0.5,
        "with abspos legend, A should move to y=0, got {a_rect:?}"
    );
    assert!(
        (b_rect.y - (a_rect.y + a_rect.height) - 32.0).abs() < 0.5,
        "A-to-B gap must remain 32px after legend becomes abspos"
    );

    // 3. Toggle <legend> back to static: it becomes rendered legend again.
    doc.mutate().set_attribute(
        leg,
        qual_name!("style"),
        "position:static; height:20px; padding:0; margin:0;",
    );
    doc.resolve_at_time_origin();

    let leg_rect = doc.bounding_client_rect(leg).unwrap();
    let a_rect = doc.bounding_client_rect(a).unwrap();
    let b_rect = doc.bounding_client_rect(b).unwrap();
    assert!(
        (a_rect.y - (leg_rect.y + leg_rect.height)).abs() < 0.5,
        "legend restored to static should sit directly above A again, leg={leg_rect:?}, a={a_rect:?}"
    );
    assert!((b_rect.y - (a_rect.y + a_rect.height) - 32.0).abs() < 0.5);
}

#[test]
fn fieldset_flex_wraps_bare_text_and_sorts_order() {
    let doc = make_doc(
        r#"<!DOCTYPE html>
        <html><body style="margin:0;">
            <fieldset style="display:flex; flex-direction:column; gap:10px; padding:0; border:0; margin:0;">
                <legend style="height:20px; padding:0; margin:0;">L</legend>
                <div id="second" style="order:2; height:20px;">2</div>
                bare text
                <div id="first" style="order:-1; height:20px;">1</div>
            </fieldset>
        </body></html>"#,
    );

    let first = doc.bounding_client_rect(node(&doc, "#first")).unwrap();
    let second = doc.bounding_client_rect(node(&doc, "#second")).unwrap();
    assert!(
        first.y < second.y,
        "order:-1 item must lay out above order:2 item inside flex fieldset (first={first:?}, second={second:?})"
    );
}
