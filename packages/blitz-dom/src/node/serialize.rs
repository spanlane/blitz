//! Serialization of nodes to HTML, and of inline `<svg>` subtrees to SVG source for usvg.

use html_escape::{encode_quoted_attribute_to_string, encode_text_to_string};
use markup5ever::{Namespace, QualName, local_name, ns};
use style::color::AbsoluteColor;
use style::properties::ComputedValues;
use style::values::computed::svg::SVGPaintKind;
use style_traits::values::ToCss;
use stylo_taffy::CopyStyleGetters;

use super::{Node, NodeData};

#[derive(Clone, Copy)]
enum OutputStyle {
    Normal,
    Pretty,
}

#[derive(Clone, Copy)]
struct SerializeOpts {
    style: OutputStyle,
    /// Replace `currentColor` in attribute values with the element's computed `color`
    resolve_current_color: bool,
    /// Write the `xmlns` declarations that XML needs and HTML serialization leaves out, so that
    /// the element and attribute namespaces in the output match the DOM
    xml_namespaces: bool,
    /// Leave out the root element's `transform` attribute, which is applied as a CSS transform
    skip_root_transform: bool,
    /// Leave the root background to CSS box painting rather than usvg
    skip_root_background: bool,
}

impl SerializeOpts {
    const fn html(style: OutputStyle) -> Self {
        Self {
            style,
            resolve_current_color: false,
            xml_namespaces: false,
            skip_root_transform: false,
            skip_root_background: false,
        }
    }
}

const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

/// Writes an attribute's serialized name, per the HTML fragment serialization algorithm
fn write_attr_name(name: &QualName, writer: &mut String) {
    match name.ns {
        ns!() | ns!(html) => {}
        ns!(xml) => writer.push_str("xml:"),
        ns!(xmlns) if name.local.as_str() == "xmlns" => {}
        ns!(xmlns) => writer.push_str("xmlns:"),
        ns!(xlink) => writer.push_str("xlink:"),
        _ => {
            if let Some(prefix) = &name.prefix {
                writer.push_str(prefix);
                writer.push(':');
            }
        }
    }
    writer.push_str(&name.local);
}

/// Writes an attribute's name for XML output. An attribute in a namespace other than the
/// predeclared `xml` and `xlink` ones gets a prefix declared on its element, recorded in
/// `declared` so that each prefix is declared once per element. Returns `false` for attributes
/// that can't be written as XML: namespace declarations, which are written from the element and
/// attribute namespaces instead, and names that aren't valid XML names.
fn write_xml_attr_name(
    name: &QualName,
    declared: &mut Vec<(String, Namespace)>,
    writer: &mut String,
) -> bool {
    match name.ns {
        ns!(xmlns) => return false,
        ns!() if name.local.contains(':') || name.local.as_str() == "xmlns" => return false,
        ns!() => {}
        ns!(xml) => writer.push_str("xml:"),
        ns!(xlink) => writer.push_str("xlink:"),
        _ => {
            let prefix = match declared.iter().find(|(_, ns)| *ns == name.ns) {
                Some((prefix, _)) => prefix.clone(),
                None => {
                    let mut prefix = name
                        .prefix
                        .as_deref()
                        .filter(|prefix| !matches!(*prefix, "xml" | "xmlns" | "xlink"))
                        .unwrap_or("ns")
                        .to_string();
                    let base_len = prefix.len();
                    let mut suffix = 0;
                    while declared.iter().any(|(declared, _)| *declared == prefix) {
                        suffix += 1;
                        prefix.truncate(base_len);
                        prefix.push_str(&suffix.to_string());
                    }
                    writer.push_str("xmlns:");
                    writer.push_str(&prefix);
                    writer.push_str("=\"");
                    encode_quoted_attribute_to_string(&name.ns, writer);
                    writer.push_str("\" ");
                    declared.push((prefix.clone(), name.ns.clone()));
                    prefix
                }
            };
            writer.push_str(&prefix);
            writer.push(':');
        }
    }
    writer.push_str(&name.local);
    true
}

impl Node {
    /// Renders the HTML of this node and all its children as a `String` without extra whitespace.
    ///
    /// Example output:
    ///
    /// ```text
    /// <html><head /><body><main id="main"><div class="arbitrary-class" /></main></body></html>
    /// ```
    pub fn outer_html(&self) -> String {
        let mut output = String::new();
        self.write_outer_html(&mut output);
        output
    }

    /// Renders the HTML of this node and all its children as a `String` with whitespace for human
    /// readability.
    ///
    /// Example output:
    ///
    /// ```text
    /// <html>
    ///   <head />
    ///   <body>
    ///     <main id="main">
    ///       <div class="arbitrary-class" />
    ///     </main>
    ///   </body>
    /// </html>
    /// ```
    pub fn outer_html_pretty(&self) -> String {
        let mut output = String::new();
        self.write_outer_html_pretty(&mut output);
        output
    }

    pub fn write_outer_html(&self, writer: &mut String) {
        self.write_outer_html_in_style(writer, SerializeOpts::html(OutputStyle::Normal), 0);
    }

    pub fn write_outer_html_pretty(&self, writer: &mut String) {
        self.write_outer_html_in_style(writer, SerializeOpts::html(OutputStyle::Pretty), 0);
    }

    /// Serializes this `<svg>` subtree as a standalone SVG document for usvg, with
    /// `currentColor` resolved against each element's computed `color`.
    #[cfg(feature = "svg")]
    pub fn svg_source(&self) -> String {
        let mut output = String::new();
        let opts = SerializeOpts {
            style: OutputStyle::Normal,
            resolve_current_color: true,
            xml_namespaces: true,
            skip_root_transform: true,
            skip_root_background: true,
        };
        self.write_outer_html_in_style(&mut output, opts, 0);
        output
    }

    /// The computed `fill` and `stroke` of an SVG element as legacy sRGB presentation
    /// attributes for `usvg`. Paint servers (`url(...)`) and context values are left out
    /// so the authored attribute stays in place.
    fn svg_paint_attrs(
        &self,
        style: &ComputedValues,
        current_color: &AbsoluteColor,
    ) -> Vec<(&'static str, String)> {
        let Some(el) = self.data.downcast_element() else {
            return Vec::new();
        };
        if el.name.ns != ns!(svg) {
            return Vec::new();
        }
        // On SMIL animation elements `fill` is the animation fill mode (`freeze`/`remove`),
        // not a paint attribute.
        let skip_fill = matches!(
            el.name.local.as_ref(),
            "animate" | "animateMotion" | "animateTransform" | "set"
        );
        let svg = style.get_inherited_svg();
        [
            (!skip_fill).then_some(("fill", &svg.fill)),
            Some(("stroke", &svg.stroke)),
        ]
        .into_iter()
        .flatten()
        .filter_map(|(name, paint)| {
            let value = match &paint.kind {
                SVGPaintKind::None => "none".to_owned(),
                SVGPaintKind::Color(color) => color
                    .resolve_to_absolute(current_color)
                    .into_srgb_legacy()
                    .to_css_string(),
                _ => return None,
            };
            Some((name, value))
        })
        .collect()
    }

    fn write_outer_html_in_style(&self, writer: &mut String, opts: SerializeOpts, nesting: usize) {
        const INDENT: &str = "  ";
        let style = opts.style;
        let has_children = !self.children.is_empty();
        let (current_color, paint_attrs) = if opts.resolve_current_color {
            if let Some(style) = self.primary_styles() {
                let color = style.clone_color();
                let current_color = color.into_srgb_legacy().to_css_string();
                let paint_attrs = self.svg_paint_attrs(&style, &color);
                (Some(current_color), paint_attrs)
            } else {
                (None, Vec::new())
            }
        } else {
            (None, Vec::new())
        };

        match &self.data {
            NodeData::Document(_) => {}
            NodeData::Comment { .. } => {}
            NodeData::AnonymousBlock(_) => {}
            // NodeData::Doctype { name, .. } => write!(s, "DOCTYPE {name}"),
            NodeData::Text(data) => {
                if matches!(style, OutputStyle::Pretty) {
                    for _ in 0..nesting {
                        writer.push_str(INDENT);
                    }
                }
                let in_raw_text_element = self
                    .parent
                    .and_then(|id| self.tree()[id].data.downcast_element())
                    .is_some_and(|el| {
                        // Documents are parsed with scripting disabled, so `<noscript>` is not raw text
                        el.name.ns == ns!(html)
                            && matches!(
                                el.name.local.as_ref(),
                                "style"
                                    | "script"
                                    | "xmp"
                                    | "iframe"
                                    | "noembed"
                                    | "noframes"
                                    | "plaintext"
                            )
                    });
                if in_raw_text_element {
                    writer.push_str(data.content.as_str());
                } else {
                    encode_text_to_string(data.content.as_str(), writer);
                }
                if matches!(style, OutputStyle::Pretty) {
                    writer.push('\n');
                }
            }
            NodeData::Element(data) => {
                if matches!(style, OutputStyle::Pretty) {
                    for _ in 0..nesting {
                        writer.push_str(INDENT);
                    }
                }
                writer.push('<');
                writer.push_str(&data.name.local);

                if opts.xml_namespaces {
                    let parent_ns = (nesting > 0)
                        .then(|| self.parent.and_then(|id| self.tree()[id].element_data()))
                        .flatten()
                        .map(|parent| &parent.name.ns);
                    if data.name.ns != *parent_ns.unwrap_or(&ns!()) {
                        writer.push_str(" xmlns=\"");
                        encode_quoted_attribute_to_string(&data.name.ns, writer);
                        writer.push('"');
                    }
                    if nesting == 0 {
                        writer.push_str(" xmlns:xlink=\"");
                        writer.push_str(XLINK_NS);
                        writer.push('"');
                    }
                }

                let mut declared_prefixes = Vec::new();
                for attr in data.attrs() {
                    if opts.skip_root_transform
                        && nesting == 0
                        && attr.name.ns == ns!()
                        && attr.name.local == local_name!("transform")
                    {
                        continue;
                    }
                    if attr.name.ns == ns!()
                        && paint_attrs
                            .iter()
                            .any(|(name, _)| &*attr.name.local == *name)
                    {
                        continue;
                    }
                    writer.push(' ');
                    if opts.xml_namespaces {
                        if !write_xml_attr_name(&attr.name, &mut declared_prefixes, writer) {
                            writer.pop();
                            continue;
                        }
                    } else {
                        write_attr_name(&attr.name, writer);
                    }
                    writer.push_str("=\"");
                    #[allow(clippy::unnecessary_unwrap)] // Convert to if-let chain once stabilised
                    if current_color.is_some() && attr.value.contains("currentColor") {
                        let value = attr
                            .value
                            .replace("currentColor", current_color.as_ref().unwrap());
                        encode_quoted_attribute_to_string(&value, writer);
                    } else {
                        encode_quoted_attribute_to_string(&attr.value, writer);
                    }
                    if opts.skip_root_background
                        && nesting == 0
                        && attr.name.ns == ns!()
                        && attr.name.local == local_name!("style")
                    {
                        if !attr.value.trim().is_empty() {
                            writer.push(';');
                        }
                        writer.push_str("background-color:initial!important");
                    }
                    writer.push('"');
                }
                for (name, value) in &paint_attrs {
                    writer.push(' ');
                    writer.push_str(name);
                    writer.push_str("=\"");
                    encode_quoted_attribute_to_string(value, writer);
                    writer.push('"');
                }
                if opts.skip_root_background
                    && nesting == 0
                    && data.attr(local_name!("style")).is_none()
                {
                    writer.push_str(" style=\"background-color:initial!important\"");
                }
                if !has_children {
                    writer.push_str(" /");
                }
                writer.push('>');
                if matches!(style, OutputStyle::Pretty) {
                    writer.push('\n');
                }

                if has_children {
                    for &child_id in &self.children {
                        self.tree()[child_id].write_outer_html_in_style(writer, opts, nesting + 1);
                    }

                    if matches!(style, OutputStyle::Pretty) {
                        for _ in 0..nesting {
                            writer.push_str(INDENT);
                        }
                    }
                    writer.push_str("</");
                    writer.push_str(&data.name.local);
                    writer.push('>');
                    if matches!(style, OutputStyle::Pretty) {
                        writer.push('\n');
                    }
                }
            }
        }
    }
}

#[cfg(all(test, feature = "svg"))]
mod tests {
    use blitz_traits::node_id::NodeId;
    use markup5ever::{LocalName, Namespace, Prefix, QualName, local_name, ns};

    use crate::{Attribute, BaseDocument, DocumentConfig, ElementData, NodeData};

    fn qual_name(prefix: Option<&str>, ns: Namespace, local: &str) -> QualName {
        QualName::new(prefix.map(Prefix::from), ns, LocalName::from(local))
    }

    fn attr(name: &str, value: &str) -> Attribute {
        Attribute {
            name: qual_name(None, ns!(), name),
            value: value.into(),
        }
    }

    fn doc_with_author_css(css: &str) -> (BaseDocument, NodeId, NodeId) {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(blitz_traits::shell::Viewport::new(
                200,
                200,
                1.0,
                blitz_traits::shell::ColorScheme::Light,
            )),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name(None, ns!(html), "html"), vec![]);
        let head = mutator.create_element(qual_name(None, ns!(html), "head"), vec![]);
        let style = mutator.create_element(qual_name(None, ns!(html), "style"), vec![]);
        let css_text = mutator.create_text_node(css);
        let body = mutator.create_element(qual_name(None, ns!(html), "body"), vec![]);
        mutator.append_children(style, &[css_text]);
        mutator.append_children(head, &[style]);
        mutator.append_children(html, &[head, body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.upsert_stylesheet_for_node(style);
        (doc, html, body)
    }

    fn first_fill_paint(group: &usvg::Group) -> Option<usvg::Paint> {
        group.children().iter().find_map(|node| match node {
            usvg::Node::Group(child) => first_fill_paint(child),
            usvg::Node::Path(path) => Some(path.fill()?.paint().clone()),
            _ => None,
        })
    }

    fn first_fill_rgb(group: &usvg::Group) -> Option<(u8, u8, u8)> {
        match first_fill_paint(group)? {
            usvg::Paint::Color(c) => Some((c.red, c.green, c.blue)),
            _ => None,
        }
    }

    fn first_stroke_rgb(group: &usvg::Group) -> Option<(u8, u8, u8)> {
        group.children().iter().find_map(|node| match node {
            usvg::Node::Group(child) => first_stroke_rgb(child),
            usvg::Node::Path(path) => match path.stroke()?.paint() {
                usvg::Paint::Color(c) => Some((c.red, c.green, c.blue)),
                _ => None,
            },
            _ => None,
        })
    }

    #[test]
    fn svg_source_declares_namespaces() {
        let mut doc = BaseDocument::new(DocumentConfig::default());
        let mut element = |name: QualName, attrs: Vec<Attribute>| {
            doc.create_node(NodeData::Element(Box::new(ElementData::new(name, attrs))))
        };
        let svg = element(qual_name(None, ns!(svg), "svg"), vec![]);
        let foreign = element(
            qual_name(None, Namespace::from("urn:notsvg"), "rect"),
            vec![],
        );
        let rect = element(
            QualName::new(None, ns!(svg), local_name!("rect")),
            vec![
                Attribute {
                    name: qual_name(Some("svg"), ns!(svg), "href"),
                    value: "#a".into(),
                },
                Attribute {
                    name: qual_name(Some("xlink"), Namespace::from("urn:notxlink"), "href"),
                    value: "#b".into(),
                },
            ],
        );
        doc.mutate().append_children(svg, &[foreign, rect]);

        let source = doc.get_node(svg).unwrap().svg_source();
        assert_eq!(
            source,
            concat!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" style="background-color:initial!important">"#,
                r#"<rect xmlns="urn:notsvg" />"#,
                r##"<rect xmlns:svg="http://www.w3.org/2000/svg" svg:href="#a" xmlns:ns="urn:notxlink" ns:href="#b" />"##,
                "</svg>",
            )
        );
        assert!(crate::util::parse_svg(source.as_bytes(), &Default::default(), None).is_ok());
    }

    #[test]
    fn svg_source_leaves_root_background_to_css() {
        for background in [None, Some(""), Some("background-color:red")] {
            let mut doc = BaseDocument::new(DocumentConfig::default());
            let mut attrs = vec![Attribute {
                name: qual_name(None, ns!(), "background-color"),
                value: "blue".into(),
            }];
            if let Some(value) = background {
                attrs.push(Attribute {
                    name: qual_name(None, ns!(), "style"),
                    value: value.into(),
                });
            }
            let svg = doc.create_node(NodeData::Element(Box::new(ElementData::new(
                qual_name(None, ns!(svg), "svg"),
                attrs,
            ))));
            let style = doc.create_node(NodeData::Element(Box::new(ElementData::new(
                qual_name(None, ns!(svg), "style"),
                vec![],
            ))));
            let text = doc.create_text_node("svg { background-color: green }");
            doc.mutate().append_children(style, &[text]);
            doc.mutate().append_children(svg, &[style]);

            let source = doc.get_node(svg).unwrap().svg_source();
            let image =
                crate::util::parse_svg(source.as_bytes(), &Default::default(), None).unwrap();
            assert!(image.tree.root().children().is_empty(), "{source}");
        }
    }

    fn has_visible_stroked_path(group: &usvg::Group) -> bool {
        group.children().iter().any(|node| match node {
            usvg::Node::Path(path) => path.is_visible() && path.stroke().is_some(),
            usvg::Node::Group(child) => has_visible_stroked_path(child),
            _ => false,
        })
    }

    #[test]
    fn svg_source_resolves_modern_current_color_to_legacy_srgb_for_usvg() {
        for css_color in [
            "oklch(0.556 0 0)",
            "color-mix(in oklab, #5b8def 85%, transparent)",
        ] {
            let mut doc = BaseDocument::new(DocumentConfig {
                viewport: Some(blitz_traits::shell::Viewport::new(
                    200,
                    200,
                    1.0,
                    blitz_traits::shell::ColorScheme::Light,
                )),
                ..Default::default()
            });
            let root_id = doc.root_node().id;
            let mut mutator = doc.mutate();
            let html = mutator.create_element(qual_name(None, ns!(html), "html"), vec![]);
            let body = mutator.create_element(
                qual_name(None, ns!(html), "body"),
                vec![Attribute {
                    name: qual_name(None, ns!(), "style"),
                    value: format!("color: {css_color};"),
                }],
            );
            let svg = mutator.create_element(
                qual_name(None, ns!(svg), "svg"),
                vec![
                    Attribute {
                        name: qual_name(None, ns!(), "viewBox"),
                        value: "0 0 24 24".into(),
                    },
                    Attribute {
                        name: qual_name(None, ns!(), "fill"),
                        value: "none".into(),
                    },
                    Attribute {
                        name: qual_name(None, ns!(), "stroke"),
                        value: "currentColor".into(),
                    },
                    Attribute {
                        name: qual_name(None, ns!(), "stroke-width"),
                        value: "2".into(),
                    },
                ],
            );
            let path = mutator.create_element(
                qual_name(None, ns!(svg), "path"),
                vec![Attribute {
                    name: qual_name(None, ns!(), "d"),
                    value: "M5 12h14".into(),
                }],
            );
            mutator.append_children(svg, &[path]);
            mutator.append_children(body, &[svg]);
            mutator.append_children(html, &[body]);
            mutator.append_children(root_id, &[html]);
            drop(mutator);

            doc.resolve_at_frame_time();

            let source = doc.get_node(svg).unwrap().svg_source();
            assert!(
                !source.contains("oklch(") && !source.contains("oklab("),
                "expected legacy sRGB serialization for `{css_color}`, got: {source}"
            );
            assert!(
                source.contains(r#"stroke="rgb("#) || source.contains(r#"stroke="rgba("#),
                "expected legacy rgb()/rgba() stroke attribute for `{css_color}`, got: {source}"
            );

            let image = crate::util::parse_svg(source.as_bytes(), &doc.font_ctx, None).unwrap();
            assert!(
                has_visible_stroked_path(image.tree.root()),
                "expected usvg to parse a visible stroked path for `{css_color}`, source: {source}"
            );
        }
    }

    #[test]
    fn svg_source_inherits_css_fill_on_polygon_and_rebuilds_on_theme_change() {
        let (mut doc, html, body) = doc_with_author_css(
            r#"
            :root { --foreground: oklch(0.145 0 0); }
            .dark { --foreground: oklch(0.985 0 0); }
            .fill-foreground { fill: var(--foreground); }
            "#,
        );
        let mut mutator = doc.mutate();
        let svg = mutator.create_element(
            qual_name(None, ns!(svg), "svg"),
            vec![
                attr("class", "fill-foreground"),
                attr("width", "30"),
                attr("height", "10"),
                attr("viewBox", "0 0 30 10"),
            ],
        );
        let polygon = mutator.create_element(
            qual_name(None, ns!(svg), "polygon"),
            vec![attr("points", "0,0 30,0 15,10")],
        );
        mutator.append_children(svg, &[polygon]);
        mutator.append_children(body, &[svg]);
        drop(mutator);

        doc.resolve_at_frame_time();

        let light_source = doc.get_node(svg).unwrap().svg_source();
        assert!(
            !light_source.contains("oklch("),
            "expected legacy sRGB fill for polygon, got: {light_source}"
        );
        let light_tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        let light_rgb = first_fill_rgb(light_tree.root())
            .expect("expected polygon to inherit computed CSS fill");
        assert!(
            light_rgb.0 < 30 && light_rgb.1 < 30 && light_rgb.2 < 30,
            "expected dark light-mode foreground fill, got {light_rgb:?} ({light_source})"
        );

        doc.mutate()
            .set_attribute(html, qual_name(None, ns!(), "class"), "dark");
        doc.resolve_at_frame_time();

        let dark_tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        let dark_rgb = first_fill_rgb(dark_tree.root())
            .expect("expected rebuilt SVG tree to carry dark-mode fill");
        assert!(
            dark_rgb.0 > 240 && dark_rgb.1 > 240 && dark_rgb.2 > 240,
            "expected light dark-mode foreground fill after toggling .dark, got {dark_rgb:?}"
        );
    }

    #[test]
    fn svg_source_css_fill_current_color_overrides_presentation_fill_none_without_duplicates() {
        let (mut doc, _html, body) = doc_with_author_css(
            r#"
            .fill-current { fill: currentColor; }
            [data-state="on"] .state-fill { fill: currentColor; }
            "#,
        );
        let mut mutator = doc.mutate();
        let wrapper = mutator.create_element(
            qual_name(None, ns!(html), "div"),
            vec![attr("style", "color: rgb(234, 179, 8);")],
        );
        let svg = mutator.create_element(
            qual_name(None, ns!(svg), "svg"),
            vec![
                attr("width", "24"),
                attr("height", "24"),
                attr("viewBox", "0 0 24 24"),
                attr("fill", "none"),
                attr("stroke", "currentColor"),
                attr("class", "fill-current"),
            ],
        );
        let polygon = mutator.create_element(
            qual_name(None, ns!(svg), "polygon"),
            vec![attr(
                "points",
                "12,2 15,9 22,9 17,14 19,21 12,17 5,21 7,14 2,9 9,9",
            )],
        );
        mutator.append_children(svg, &[polygon]);
        mutator.append_children(wrapper, &[svg]);
        mutator.append_children(body, &[wrapper]);
        drop(mutator);

        doc.resolve_at_frame_time();

        let source = doc.get_node(svg).unwrap().svg_source();
        let open_svg_tag = source.split('>').next().unwrap();
        assert_eq!(
            open_svg_tag.matches(" fill=\"").count(),
            1,
            "expected exactly one fill attribute on <svg>, got: {source}"
        );
        assert!(
            !open_svg_tag.contains(r#"fill="none""#),
            "expected CSS fill: currentColor to replace raw fill=\"none\", got: {source}"
        );
        let tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        assert_eq!(first_fill_rgb(tree.root()), Some((234, 179, 8)));
        assert_eq!(first_stroke_rgb(tree.root()), Some((234, 179, 8)));

        // Removing the CSS class restores presentation fill="none" on rebuild.
        doc.mutate()
            .set_attribute(svg, qual_name(None, ns!(), "class"), "state-fill");
        doc.resolve_at_frame_time();
        let hollow_tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        assert!(
            first_fill_paint(hollow_tree.root()).is_none(),
            "expected hollow fill after removing .fill-current"
        );

        // Toggling data-state="on" on ancestor re-applies fill: currentColor via CONSTRUCT_BOX.
        doc.mutate()
            .set_attribute(wrapper, qual_name(None, ns!(), "data-state"), "on");
        doc.resolve_at_frame_time();
        let active_tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        assert_eq!(first_fill_rgb(active_tree.root()), Some((234, 179, 8)));
    }

    #[test]
    fn svg_source_preserves_fill_none_without_author_css_fill() {
        let (mut doc, _html, body) = doc_with_author_css("");
        let mut mutator = doc.mutate();
        let wrapper = mutator.create_element(
            qual_name(None, ns!(html), "div"),
            vec![attr("style", "color: rgb(30, 40, 50);")],
        );
        let svg = mutator.create_element(
            qual_name(None, ns!(svg), "svg"),
            vec![
                attr("width", "24"),
                attr("height", "24"),
                attr("viewBox", "0 0 24 24"),
                attr("fill", "none"),
                attr("stroke", "currentColor"),
                attr("stroke-width", "2"),
            ],
        );
        let polygon = mutator.create_element(
            qual_name(None, ns!(svg), "polygon"),
            vec![attr(
                "points",
                "12,2 15,9 22,9 17,14 19,21 12,17 5,21 7,14 2,9 9,9",
            )],
        );
        mutator.append_children(svg, &[polygon]);
        mutator.append_children(wrapper, &[svg]);
        mutator.append_children(body, &[wrapper]);
        drop(mutator);

        doc.resolve_at_frame_time();

        let source = doc.get_node(svg).unwrap().svg_source();
        let open_svg_tag = source.split('>').next().unwrap();
        assert_eq!(
            open_svg_tag.matches(" fill=\"").count(),
            1,
            "expected single fill=\"none\" attribute on <svg>, got: {source}"
        );
        assert!(
            open_svg_tag.contains(r#"fill="none""#),
            "expected fill=\"none\" to be preserved, got: {source}"
        );
        let tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        assert!(
            first_fill_paint(tree.root()).is_none(),
            "expected hollow shape with fill=\"none\", got source: {source}"
        );
        assert_eq!(first_stroke_rgb(tree.root()), Some((30, 40, 50)));
    }

    #[test]
    fn svg_source_preserves_paint_server_url_gradient() {
        let (mut doc, _html, body) = doc_with_author_css("");
        let mut mutator = doc.mutate();
        let svg = mutator.create_element(
            qual_name(None, ns!(svg), "svg"),
            vec![
                attr("width", "100"),
                attr("height", "100"),
                attr("viewBox", "0 0 100 100"),
            ],
        );
        let defs = mutator.create_element(qual_name(None, ns!(svg), "defs"), vec![]);
        let grad = mutator.create_element(
            qual_name(None, ns!(svg), "linearGradient"),
            vec![attr("id", "grad")],
        );
        let stop0 = mutator.create_element(
            qual_name(None, ns!(svg), "stop"),
            vec![attr("offset", "0%"), attr("stop-color", "#3b82f6")],
        );
        let stop1 = mutator.create_element(
            qual_name(None, ns!(svg), "stop"),
            vec![attr("offset", "100%"), attr("stop-color", "#93c5fd")],
        );
        let path = mutator.create_element(
            qual_name(None, ns!(svg), "path"),
            vec![attr("fill", "url(#grad)"), attr("d", "M0 0h100v100H0z")],
        );
        mutator.append_children(grad, &[stop0, stop1]);
        mutator.append_children(defs, &[grad]);
        mutator.append_children(svg, &[defs, path]);
        mutator.append_children(body, &[svg]);
        drop(mutator);

        doc.resolve_at_frame_time();

        let source = doc.get_node(svg).unwrap().svg_source();
        assert!(
            source.contains(r#"fill="url(#grad)""#),
            "expected paint server url(#grad) to be preserved verbatim, got: {source}"
        );
        let tree = doc
            .get_node(svg)
            .unwrap()
            .element_data()
            .unwrap()
            .svg_data()
            .unwrap();
        assert!(
            matches!(
                first_fill_paint(tree.root()),
                Some(usvg::Paint::LinearGradient(_))
            ),
            "expected usvg LinearGradient paint for url(#grad), source: {source}"
        );
    }
}
