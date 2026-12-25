//! CSS `scroll-padding-*` computed-value serialization (`resolved_style_value`),
//! pixel resolution (`resolved_scroll_padding`), and `scroll_into_view` offsets.

use blitz_dom::{ScrollBehavior, ScrollLogicalPosition};
use blitz_test_harness::Harness;

#[test]
fn scroll_padding_computed_values_and_scroll_into_view() {
    let mut harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <div id="auto-box" style="width:200px; height:200px; overflow:auto;"></div>
            <div id="px-4" style="width:200px; height:200px; overflow:auto; scroll-padding-block:4px;"></div>
            <div id="px-24" style="width:200px; height:200px; overflow:auto; scroll-padding-block:24px;"></div>
            <div id="pct-calc" style="width:200px; height:200px; overflow-y:auto; overflow-x:hidden; scroll-padding-top:20%; scroll-padding-bottom:calc(10% + 50px);">
                <div style="height:300px;"></div>
                <div id="target" style="height:40px;"></div>
                <div style="height:300px;"></div>
            </div>
        </body></html>"#,
    );

    let auto_box = harness.node("#auto-box");
    let px_4 = harness.node("#px-4");
    let px_24 = harness.node("#px-24");
    let pct_calc = harness.node("#pct-calc");
    let target = harness.node("#target");

    {
        let doc = harness.base();

        // WPT computed-value serialization must remain intact
        assert_eq!(
            doc.resolved_style_value(auto_box, "scroll-padding-top"),
            "auto"
        );
        assert_eq!(doc.resolved_style_value(px_4, "scroll-padding-top"), "4px");
        assert_eq!(
            doc.resolved_style_value(px_4, "scroll-padding-bottom"),
            "4px"
        );
        assert_eq!(
            doc.resolved_style_value(px_24, "scroll-padding-top"),
            "24px"
        );
        assert_eq!(
            doc.resolved_style_value(px_24, "scroll-padding-bottom"),
            "24px"
        );
        assert_eq!(
            doc.resolved_style_value(pct_calc, "scroll-padding-top"),
            "20%"
        );
        assert_eq!(
            doc.resolved_style_value(pct_calc, "scroll-padding-bottom"),
            "calc(10% + 50px)"
        );

        // Pixel resolution against client_height = 200px:
        // top = 20% of 200 = 40px, bottom = 10% of 200 + 50 = 70px
        assert_eq!(doc.resolved_scroll_padding(auto_box), [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(doc.resolved_scroll_padding(px_4), [4.0, 0.0, 4.0, 0.0]);
        assert_eq!(doc.resolved_scroll_padding(px_24), [24.0, 0.0, 24.0, 0.0]);
        assert_eq!(
            doc.resolved_scroll_padding(pct_calc),
            [40.0, 0.0, 70.0, 0.0]
        );
    }

    // scroll_into_view Start: target_y = 300, pad_top = 40 -> 260
    {
        let mut doc = harness.base_mut();
        doc.scroll_into_view(
            target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Start,
            ScrollLogicalPosition::Start,
        );
    }
    assert_eq!(
        harness.base().get_node(pct_calc).unwrap().scroll_offset().y,
        260.0
    );

    // scroll_into_view End: target_end = 340, viewport(200) - pad_bottom(70) = 130 -> 210
    {
        let mut doc = harness.base_mut();
        doc.scroll_into_view(
            target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::End,
            ScrollLogicalPosition::Start,
        );
    }
    assert_eq!(
        harness.base().get_node(pct_calc).unwrap().scroll_offset().y,
        210.0
    );

    // scroll_into_view Nearest from 0: target [300, 340] exceeds optimal bottom 130 -> 210
    {
        let mut doc = harness.base_mut();
        doc.scroll_to(pct_calc, 0.0, 0.0, ScrollBehavior::Instant);
        doc.scroll_into_view(
            target,
            ScrollBehavior::Instant,
            ScrollLogicalPosition::Nearest,
            ScrollLogicalPosition::Nearest,
        );
    }
    assert_eq!(
        harness.base().get_node(pct_calc).unwrap().scroll_offset().y,
        210.0
    );
}
