use euclid::default::{Point2D, Rect, Size2D};
use kurbo::{Affine, Vec2};
use style::{
    properties::generated::style_structs::Box as BoxStyleStruct,
    values::{
        computed::{CSSPixelLength, Rotate, TransformBox},
        generics::transform::{Scale, Translate},
    },
};

/// Compute the transform reference box for an element with a CSS layout box,
/// in the element's border-box local coordinate space.
///
/// Per CSS Transforms 1 §5 (`transform-box`), for elements with an associated
/// CSS layout box, `content-box` and `fill-box` use the content box, while
/// `border-box`, `stroke-box`, and `view-box` use the border box.
pub fn css_transform_reference_box(
    layout: &taffy::Layout,
    transform_box: TransformBox,
) -> Rect<CSSPixelLength> {
    match transform_box {
        TransformBox::ContentBox | TransformBox::FillBox => {
            let left = layout.border.left + layout.padding.left;
            let top = layout.border.top + layout.padding.top;
            let width =
                (layout.size.width - left - layout.border.right - layout.padding.right).max(0.0);
            let height =
                (layout.size.height - top - layout.border.bottom - layout.padding.bottom).max(0.0);
            Rect::new(
                Point2D::new(CSSPixelLength::new(left), CSSPixelLength::new(top)),
                Size2D::new(CSSPixelLength::new(width), CSSPixelLength::new(height)),
            )
        }
        TransformBox::BorderBox | TransformBox::StrokeBox | TransformBox::ViewBox => Rect::new(
            Point2D::new(CSSPixelLength::new(0.0), CSSPixelLength::new(0.0)),
            Size2D::new(
                CSSPixelLength::new(layout.size.width),
                CSSPixelLength::new(layout.size.height),
            ),
        ),
    }
}

// 6. Current Transformation Matrix
//
// The transformation matrix is computed from the transform, transform-origin, translate, rotate, scale, and offset properties as follows:
//
//   - Start with the identity matrix.
//   - Translate by the computed X, Y, and Z values of transform-origin.
//   - Translate by the computed X, Y, and Z values of translate.
//   - Rotate by the computed <angle> about the specified axis of rotate.
//   - Scale by the computed X, Y, and Z values of scale.
//   - Translate and rotate by the transform specified by offset.
//   - Multiply by each of the transform functions in transform from left to right.
//   - Translate by the negated computed X, Y and Z values of transform-origin.
//
// <https://drafts.csswg.org/css-transforms-2/#ctm>
pub fn resolve_2d_transform(
    box_styles: &BoxStyleStruct,
    reference_box: Rect<CSSPixelLength>,
) -> Option<Affine> {
    let translate = match &box_styles.translate {
        Translate::None => None,
        Translate::Translate(x, y, _z) => Some(Vec2 {
            x: x.resolve(reference_box.width()).px() as f64,
            y: y.resolve(reference_box.height()).px() as f64,
        }),
    };

    let rotate = match &box_styles.rotate {
        Rotate::None => None,
        Rotate::Rotate(angle) => Some(angle.radians64()),
        // A rotation about the z axis stays in the plane; the sign of the
        // axis component decides the direction, its magnitude cancels out.
        Rotate::Rotate3D(x, y, z, angle) if *x == 0.0 && *y == 0.0 && *z != 0.0 => {
            Some(angle.radians64() * z.signum() as f64)
        }
        // TODO: support 3D transforms
        Rotate::Rotate3D(_, _, _, _) => None,
    };

    let scale_transform = match &box_styles.scale {
        Scale::None => None,
        Scale::Scale(x, y, _z) => Some(Vec2 {
            x: *x as f64,
            y: *y as f64,
        }),
    };

    let transform = if box_styles.transform.0.is_empty() {
        None
    } else {
        box_styles
            .transform
            .to_transform_3d_matrix(Some(&reference_box))
            .ok()
            // The `has_3d` flag means a 3d function appeared in the list, not that the
            // matrix needs 3d: `translate3d(x, y, 0)` sets it while resolving to a
            // plain 2d translation, and `scale3d(s, s, s)` sets `m33 = s` without
            // introducing any Z-to-XY coupling or perspective.
            //
            // Accept any orthographic/affine Z-preserving matrix with zero Z-to-XY
            // coupling and zero perspective, projecting its 2D components to
            // `kurbo::Affine` while continuing to reject true 3D rotations and
            // perspective transforms.
            //
            // TODO: support full 3D transforms. Outside a 3d rendering context the
            // spec still applies the transform as a painting effect -- its own example
            // paints `rotateY(50deg)` narrower.
            // See: https://drafts.csswg.org/css-transforms-2/#3d-transform-rendering
            .filter(|(t, _has_3d)| {
                t.m13 == 0.0
                    && t.m23 == 0.0
                    && t.m31 == 0.0
                    && t.m32 == 0.0
                    && t.m14 == 0.0
                    && t.m24 == 0.0
                    && t.m34 == 0.0
                    && t.m44 == 1.0
            })
            .map(|(t, _)| {
                // See: https://drafts.csswg.org/css-transforms-2/#two-dimensional-subset
                // And https://docs.rs/kurbo/latest/kurbo/struct.Affine.html#method.new
                Affine::new([t.m11, t.m12, t.m21, t.m22, t.m41, t.m42].map(|v| v as f64))
            })
    };

    // TODO: support the "offset" property
    // <https://developer.mozilla.org/en-US/docs/Web/CSS/Reference/Properties/offset>

    if translate.is_none() && rotate.is_none() && scale_transform.is_none() && transform.is_none() {
        return None;
    }

    // Apply the transform origin by:
    //   - Translating by the origin offset
    //   - Applying our transform
    //   - Translating by the inverse of the origin offset
    let transform_origin = &box_styles.transform_origin;
    let origin_translation = Affine::translate(Vec2 {
        x: (reference_box.origin.x + transform_origin.horizontal.resolve(reference_box.width()))
            .px() as f64,
        y: (reference_box.origin.y + transform_origin.vertical.resolve(reference_box.height())).px()
            as f64,
    });

    let mut resolved = Affine::IDENTITY;

    if let Some(translation) = translate {
        resolved *= Affine::translate(translation)
    }

    if let Some(rotation) = rotate {
        resolved *= Affine::rotate(rotation)
    }

    if let Some(scale_transform) = scale_transform {
        resolved *= Affine::scale_non_uniform(scale_transform.x, scale_transform.y)
    }

    if let Some(transform) = transform {
        resolved *= transform;
    }

    resolved = origin_translation * resolved * origin_translation.inverse();

    if resolved != Affine::IDENTITY {
        Some(resolved)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};
    use blitz_traits::shell::{ColorScheme, Viewport};
    use euclid::default::{Point2D, Size2D};

    fn resolve_div_transform(transform_css: &str) -> Option<Affine> {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(qual_name!("body", html), vec![]);
        let div = mutator.create_element(
            qual_name!("div", html),
            vec![Attribute {
                name: qual_name!("style"),
                value: format!(
                    "width: 100px; height: 100px; transform-origin: 0px 0px; transform: {transform_css};"
                ),
            }],
        );
        mutator.append_children(body, &[div]);
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        doc.resolve_at_frame_time();

        let styles = doc.get_node(div).unwrap().primary_styles().unwrap();
        let reference_box = Rect::new(
            Point2D::new(CSSPixelLength::new(0.0), CSSPixelLength::new(0.0)),
            Size2D::new(CSSPixelLength::new(100.0), CSSPixelLength::new(100.0)),
        );
        resolve_2d_transform(styles.get_box(), reference_box)
    }

    fn assert_affine_approx(actual: Affine, expected: [f64; 6]) {
        let coeffs = actual.as_coeffs();
        for (i, (a, e)) in coeffs.iter().zip(expected.iter()).enumerate() {
            assert!(
                (a - e).abs() < 1e-5,
                "coeff[{i}] mismatch: actual={coeffs:?}, expected={expected:?}"
            );
        }
    }

    #[test]
    fn scale3d_and_translate3d_project_to_2d_affine() {
        let combined = resolve_div_transform(
            "translate3d(10px, 20px, 0px) scale3d(0.95, 0.95, 0.95)",
        )
        .expect("translate3d + scale3d should resolve to a 2D Affine");
        assert_affine_approx(combined, [0.95, 0.0, 0.0, 0.95, 10.0, 20.0]);

        let scale_only = resolve_div_transform("scale3d(0.95, 0.95, 0.95)")
            .expect("scale3d(s, s, s) should resolve to a 2D Affine");
        assert_affine_approx(scale_only, [0.95, 0.0, 0.0, 0.95, 0.0, 0.0]);

        let translate_z = resolve_div_transform("translate3d(10px, 20px, 5px)")
            .expect("orthographic translate3d with non-zero Z should project to 2D Affine");
        assert_affine_approx(translate_z, [1.0, 0.0, 0.0, 1.0, 10.0, 20.0]);
    }

    #[test]
    fn true_3d_rotations_and_perspective_are_rejected() {
        assert_eq!(resolve_div_transform("rotateX(45deg)"), None);
        assert_eq!(resolve_div_transform("rotateY(45deg)"), None);
        assert_eq!(resolve_div_transform("perspective(500px)"), None);
        assert_eq!(
            resolve_div_transform("perspective(500px) translateZ(10px)"),
            None
        );
    }
}
