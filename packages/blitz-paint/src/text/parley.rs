use anyrender::{AntiAliasing, GlyphPixelSnap, PaintScene};
use blitz_dom::CopyStyleGetters;
use blitz_dom::text_overflow::{Cut, LineClampLayout, Marker, TextOverflowLayout};
use blitz_dom::{BaseDocument, NodeId, node::TextBrush};
use kurbo::{Affine, Rect};
use parley::{Affinity, Cursor, GlyphRun, Layout, Line, PositionedLayoutItem, Selection};
use peniko::Fill;
use std::sync::Arc;
use style::computed_values::position::T as Position;
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::bitmap_glyph::{
    BitmapCacheKey, BitmapGlyphCache, compute_bitmap_placement_transform, extract_raster_glyph,
};
use crate::color::{Color, ToColorColor as _};
use crate::text_decorations::{
    DecorationRunGeometry, DecorationStackEntry, LineDecoration, ResolvedDecoration,
    ResolvedTextShadow, WinAscentCache, draw_line_text_shadows, flush_line_decorations,
    resolve_decoration_entry,
};
use crate::{FONT_EMBOLDEN_ENABLED, SELECTION_COLOR};

/// Compute the accumulated `opacity` across inline ancestor elements strictly
/// below `inline_root_id`.
///
/// `inline_root_id`'s own opacity is intentionally excluded because `draw_node`
/// already applies it as a layer opacity around the entire inline context.
pub(crate) fn accumulated_inline_opacity(
    doc: &BaseDocument,
    node_id: NodeId,
    inline_root_id: NodeId,
) -> f32 {
    let mut opacity = 1.0_f32;
    let mut current = Some(node_id);
    while let Some(id) = current {
        if id == inline_root_id {
            break;
        }
        let Some(node) = doc.get_node(id) else {
            break;
        };
        if let Some(styles) = node.primary_styles()
            && !styles.clone_display().is_contents()
        {
            opacity *= styles.get_effects().opacity.clamp(0.0, 1.0);
            if opacity <= 0.0 {
                return 0.0;
            }
        }
        current = node.parent;
    }
    opacity
}

/// Draw the backgrounds of inline elements (e.g. `<span style="background: ...">`).
///
/// Each glyph run carries the node id of the innermost inline element it belongs to
/// (via its brush). We look up that node's `background-color` and, if non-transparent,
/// fill a rectangle covering the run's advance and its font's ascent/descent so that the
/// background sits behind the text.
///
/// The inline root's own background is painted separately (as a normal block box), so
/// runs belonging to the root are skipped to avoid drawing it twice.
pub fn draw_inline_backgrounds<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    inline_root_id: NodeId,
) {
    for line in lines {
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };

            let node_id = glyph_run.style().brush.id;
            if node_id == inline_root_id {
                continue;
            }

            let inline_opacity = accumulated_inline_opacity(doc, node_id, inline_root_id);
            if inline_opacity <= 0.0 {
                continue;
            }

            let Some(styles) = doc.get_node(node_id).and_then(|node| node.primary_styles()) else {
                continue;
            };

            let current_color = styles.clone_color();
            let bg_color = styles
                .get_background()
                .background_color
                .resolve_to_absolute(&current_color)
                .as_srgb_color()
                .multiply_alpha(inline_opacity);
            if bg_color.components[3] <= 0.0 {
                continue;
            }

            let metrics = glyph_run.run().font_metrics();
            let x = glyph_run.offset() as f64;
            let w = glyph_run.advance() as f64;
            let baseline = glyph_run.baseline() as f64;
            let y0 = baseline - metrics.ascent as f64;
            let y1 = baseline + metrics.descent as f64;
            let rect = Rect::new(x, y0, x + w, y1);

            scene.fill(
                Fill::NonZero,
                transform,
                bg_color,
                None,
                &rect,
                AntiAliasing::Enabled,
            );
        }
    }
}

/// Per glyph run values recorded while walking a line, so the line can be painted in
/// passes (shadows beneath, then glyphs) without re-resolving styles.
pub(crate) struct RunRecord {
    pub(crate) fill_color: Color,
    pub(crate) shadows: Option<Arc<[ResolvedTextShadow]>>,
}

/// Reusable scratch storage for drawing text across all inline formatting contexts in a
/// document. The vectors are cleared between uses without releasing their allocations.
#[derive(Default)]
pub struct DrawTextContext {
    stack: Vec<DecorationStackEntry>,
    path_scratch: Vec<NodeId>,
    ancestors: Vec<NodeId>,
    deco_boxes: Vec<LineDecoration>,
    run_records: Vec<RunRecord>,
    win_ascent_ratios: WinAscentCache,
    pub custom_bitmap_glyph_cache: Option<BitmapGlyphCache>,
    vector_glyphs_scratch: Vec<anyrender::Glyph>,
}

impl DrawTextContext {
    pub fn with_bitmap_glyph_cache<R>(&mut self, f: impl FnOnce(&mut BitmapGlyphCache) -> R) -> R {
        if let Some(ref mut cache) = self.custom_bitmap_glyph_cache {
            f(cache)
        } else {
            let mut global = BitmapGlyphCache::global().lock().unwrap();
            f(&mut global)
        }
    }
}

#[derive(Clone, Copy)]
pub struct TextPaintOptions {
    pub scale: f64,
    pub brush_override: Option<Color>,
    pub pixel_snap: GlyphPixelSnap,
}

impl From<f64> for TextPaintOptions {
    fn from(scale: f64) -> Self {
        Self {
            scale,
            brush_override: None,
            pixel_snap: default_glyph_pixel_snap(),
        }
    }
}

pub(crate) fn default_glyph_pixel_snap() -> GlyphPixelSnap {
    if FONT_EMBOLDEN_ENABLED {
        GlyphPixelSnap::Baseline
    } else {
        GlyphPixelSnap::Hinted
    }
}

/// An inline root's `text-overflow` record and the `(line index, cut)` of each
/// line it truncates at the current scroll position, in line order.
pub(crate) type TextOverflowCuts<'a> = (&'a TextOverflowLayout<TextBrush>, &'a [(usize, Cut)]);

/// Draw the `text-overflow` marker of a truncated line at its cut. The marker
/// is the block's: its own font(s), size, synthesis and colour, on the line's
/// baseline.
pub(crate) fn draw_text_overflow_marker(
    scene: &mut impl PaintScene,
    doc: &BaseDocument,
    transform: Affine,
    options: TextPaintOptions,
    marker: &Marker<TextBrush>,
    cut: Cut,
    baseline: f32,
) {
    let color = options.brush_override.unwrap_or_else(|| {
        doc.get_node(marker.brush.id)
            .and_then(|node| node.primary_styles())
            .map(|styles| {
                let itext = styles.get_inherited_text();
                itext
                    ._webkit_text_fill_color
                    .resolve_to_absolute(&itext.color)
                    .as_srgb_color()
            })
            .unwrap_or(Color::BLACK)
    });
    if color.components[3] <= 0.0 {
        return;
    }
    for run in &marker.runs {
        if run.font_size <= 0.0 {
            continue;
        }
        let glyph_xform = run
            .skew
            .map(|angle| Affine::skew(-angle.to_radians().tan() as f64, 0.0));
        let embolden = if FONT_EMBOLDEN_ENABLED {
            font_embolden(run.font_size as f64, color, transform)
        } else {
            kurbo::Vec2::default()
        };
        scene.draw_glyphs(
            &run.font,
            run.font_size,
            options.pixel_snap,
            &run.normalized_coords,
            embolden,
            Fill::NonZero,
            &anyrender::Paint::from(color),
            1.0, // alpha
            transform,
            glyph_xform,
            run.glyphs.iter().map(|(id, x)| anyrender::Glyph {
                id: *id as _,
                x: cut.marker_x + x,
                y: baseline,
            }),
            AntiAliasing::Enabled,
        );
    }
}

pub fn stroke_text<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    options: impl Into<TextPaintOptions>,
    inline_root_id: NodeId,
    context: &mut DrawTextContext,
) {
    stroke_text_with_overflow(
        scene,
        lines,
        doc,
        transform,
        options,
        inline_root_id,
        context,
        None,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stroke_text_with_overflow<'a>(
    scene: &mut impl PaintScene,
    lines: impl Iterator<Item = Line<'a, TextBrush>>,
    doc: &BaseDocument,
    transform: Affine,
    options: impl Into<TextPaintOptions>,
    inline_root_id: NodeId,
    context: &mut DrawTextContext,
    text_overflow: Option<TextOverflowCuts<'_>>,
    line_clamp: Option<&LineClampLayout<TextBrush>>,
) {
    let options: TextPaintOptions = options.into();
    let TextPaintOptions {
        scale,
        brush_override,
        pixel_snap,
    } = options;
    let DrawTextContext {
        stack,
        path_scratch,
        ancestors,
        deco_boxes,
        run_records,
        win_ascent_ratios,
        custom_bitmap_glyph_cache,
        vector_glyphs_scratch,
    } = context;
    stack.clear();
    path_scratch.clear();
    deco_boxes.clear();
    run_records.clear();
    vector_glyphs_scratch.clear();

    // In-flow block children take the decorations of their ancestors, even though each
    // block has its own inline layout. Atomic inlines, floats and out-of-flow boxes stop
    // the propagation: they keep their own decorations, but not those of their ancestors.
    ancestors.clear();
    let mut walk_id = inline_root_id;
    while let Some(node) = doc.get_node(walk_id) {
        if let Some(styles) = node.primary_styles() {
            let display = styles.clone_display();
            if (display.outside() == DisplayOutside::Inline
                && display.inside() != DisplayInside::Flow)
                || styles.clone_float().is_floating()
                || matches!(
                    styles.get_box().position,
                    Position::Absolute | Position::Fixed
                )
            {
                break;
            }
        }
        let Some(parent) = node.parent else { break };
        ancestors.push(parent);
        walk_id = parent;
    }

    // Persistent stack mirroring the ancestor path (outermost propagating ancestor ->
    // inline root -> current run's node) as we walk the runs. The `text-decoration-*` properties are *not*
    // inherited; instead a decoration set on an ancestor is propagated to the
    // descendant text it wraps. Rather than re-resolving styles for the whole
    // ancestor chain on every run, we cache each node's resolved values here and,
    // for each run, only resolve styles for the nodes newly descended into (popping
    // as we ascend). `path_scratch` is a reusable buffer for the run's node path.
    let mut remaining_cuts = text_overflow
        .map_or(&[][..], |(_, cuts)| cuts)
        .iter()
        .peekable();
    let max_lines = line_clamp.map_or(usize::MAX, |clamp| clamp.max_lines);
    for (line_index, line) in lines.enumerate() {
        if line_index >= max_lines {
            break;
        }
        // `line-clamp` block ellipsis takes precedence on the last visible line;
        // otherwise use horizontal `text-overflow` if this line is truncated.
        let overflow_cut = remaining_cuts
            .next_if(|(index, _)| *index == line_index)
            .map(|(_, cut)| *cut);
        let clamp_ellipsis = line_clamp
            .filter(|clamp| line_index + 1 == clamp.max_lines)
            .and_then(|clamp| clamp.ellipsis.as_ref());
        let (cut, marker) = match clamp_ellipsis {
            Some((marker, cut)) => (Some(*cut), Some(marker)),
            None => match (overflow_cut, text_overflow) {
                (Some(cut), Some((overflow, _))) => (Some(cut), Some(&overflow.marker)),
                _ => (None, None),
            },
        };
        // Decorations accumulated for this line, keyed by decorating box, so each box is
        // painted once (spanning all its runs) using its own font — matching Firefox, which
        // draws one decoration per box rather than one stepped segment per differently-sized
        // run. Clearing preserves the allocation for the next line and inline context.
        deco_boxes.clear();
        run_records.clear();
        let mut line_has_shadows = false;
        // The underline of the text an input method is composing on this line, spanning its runs.
        let mut composing: Option<LineDecoration> = None;

        // Pass 1: resolve styles for every glyph run on the line (recording the values
        // needed to paint it) and accumulate decorations. Painting is deferred so text
        // shadows can be drawn beneath *all* of the line's text and decorations.
        for item in line.items() {
            let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                continue;
            };
            let run = glyph_run.run();
            let font = run.font();
            let font_size = run.font_size();
            let metrics = run.font_metrics();
            let style = glyph_run.style();

            let css_font_size = font_size as f64 / scale;

            // Reconcile the stack with this run's ancestor path. Build the path
            // (inline root -> run node), keep the shared prefix already on the stack,
            // pop the rest, and resolve styles only for the newly-descended nodes.
            path_scratch.clear();
            let mut walk_id = Some(style.brush.id);
            while let Some(node_id) = walk_id {
                path_scratch.push(node_id);
                if node_id == inline_root_id {
                    break;
                }
                walk_id = doc.get_node(node_id).and_then(|node| node.parent);
            }
            path_scratch.extend(ancestors.iter().copied());
            path_scratch.reverse();

            let shared = stack
                .iter()
                .zip(path_scratch.iter())
                .take_while(|(entry, node_id)| entry.node_id == **node_id)
                .count();
            stack.truncate(shared);
            for &node_id in &path_scratch[shared..] {
                let entry = resolve_decoration_entry(
                    doc,
                    node_id,
                    inline_root_id,
                    stack.last(),
                    scale,
                );
                stack.push(entry);
            }

            // The glyph colour and `text-shadow` come from the run's own node (the stack
            // top): both inherit, so the innermost inline element already carries the
            // right values. Shadows are not part of a `background-clip: text` mask, so
            // they are dropped when the brush is overridden.
            let (fill_color, shadows, inline_opacity) = stack
                .last()
                .map(|e| (e.fill_color, e.text_shadows.clone(), e.inline_opacity))
                .unwrap_or((Color::BLACK, None, 1.0));
            let fill_color = brush_override
                .map(|c| c.multiply_alpha(inline_opacity))
                .unwrap_or(fill_color);
            let shadows = shadows.filter(|_| brush_override.is_none() && inline_opacity > 0.0);
            line_has_shadows |= shadows.is_some();
            run_records.push(RunRecord {
                fill_color,
                shadows,
            });

            // Accumulate this run's contribution to each decorating box on its ancestor
            // path. The decoration is drawn once per box after the whole line has been
            // walked (see `flush_line_decorations`), so mixed font sizes within a box
            // produce a single straight line rather than one stepped segment per run.
            let geometry = DecorationRunGeometry {
                baseline: glyph_run.baseline(),
                ascent: metrics.ascent,
                descent: metrics.descent,
                underline_offset: metrics.underline_offset,
                underline_size: metrics.underline_size,
                strikethrough_size: metrics.strikethrough_size,
                font: font.clone(),
                font_size,
                css_font_size,
            };
            let run_node_id = style.brush.id;
            let mut run_x0 = glyph_run.offset() as f64;
            let mut run_x1 = run_x0 + glyph_run.advance() as f64;
            // On a truncated line, decorations stop at the cut (the marker
            // itself is undecorated, as in Chrome).
            if let Some(cut) = cut {
                let Some((x0, x1)) = cut.clamp(run_x0 as f32, run_x1 as f32) else {
                    continue;
                };
                (run_x0, run_x1) = (x0 as f64, x1 as f64);
            }

            for entry in stack.iter() {
                if entry.decoration.is_none() {
                    continue;
                }
                let idx = match deco_boxes.iter().position(|d| d.node_id == entry.node_id) {
                    Some(idx) => idx,
                    None => {
                        deco_boxes.push(LineDecoration {
                            node_id: entry.node_id,
                            deco: entry.decoration.clone().unwrap(),
                            min_x: f64::INFINITY,
                            max_x: f64::NEG_INFINITY,
                            own: None,
                            first: None,
                        });
                        deco_boxes.len() - 1
                    }
                };
                let acc = &mut deco_boxes[idx];
                acc.min_x = acc.min_x.min(run_x0);
                acc.max_x = acc.max_x.max(run_x1);
                if acc.first.is_none() {
                    acc.first = Some(geometry.clone());
                }
                // A run whose innermost node is the box itself is the box's own text, so
                // its font is the one Firefox positions and sizes the decoration with.
                if entry.node_id == run_node_id {
                    acc.own = Some(geometry.clone());
                }
            }

            // A text input's editor underlines the text an input method is composing.
            if style.underline.is_some() {
                let acc = composing.get_or_insert_with(|| LineDecoration {
                    node_id: run_node_id,
                    deco: ResolvedDecoration::composition_underline(fill_color),
                    min_x: f64::INFINITY,
                    max_x: f64::NEG_INFINITY,
                    own: None,
                    first: None,
                });
                acc.min_x = acc.min_x.min(run_x0);
                acc.max_x = acc.max_x.max(run_x1);
                acc.first.get_or_insert(geometry);
            }
        }

        // Pass 2: text shadows, beneath all of the line's text and decorations.
        if line_has_shadows {
            draw_line_text_shadows(
                scene,
                &line,
                run_records,
                deco_boxes,
                win_ascent_ratios,
                transform,
                options,
                inline_root_id,
                cut,
            );
        }

        // Pass 3: the glyphs themselves.
        for (glyph_run, record) in glyph_runs(&line).zip(run_records.iter()) {
            draw_glyph_run_hybrid(
                scene,
                &glyph_run,
                record.fill_color,
                transform,
                pixel_snap,
                cut,
                custom_bitmap_glyph_cache.as_mut(),
                vector_glyphs_scratch,
            );
        }

        // Pass 4: decorations, on top of the glyphs.
        flush_line_decorations(
            scene,
            transform,
            options,
            deco_boxes,
            win_ascent_ratios,
            inline_root_id,
            line.metrics().baseline,
            None,
        );
        if let Some(composing) = composing {
            flush_line_decorations(
                scene,
                transform,
                options,
                std::slice::from_ref(&composing),
                win_ascent_ratios,
                inline_root_id,
                line.metrics().baseline,
                None,
            );
        }

        if let (Some(cut), Some(marker)) = (cut, marker) {
            draw_text_overflow_marker(
                scene,
                doc,
                transform,
                options,
                marker,
                cut,
                line.metrics().baseline,
            );
        }
    }
}

/// The glyph runs of a line, in order (matching the order of the recorded `RunRecord`s).
pub(crate) fn glyph_runs<'a, 'b>(
    line: &'b Line<'a, TextBrush>,
) -> impl Iterator<Item = GlyphRun<'a, TextBrush>> + 'b {
    line.items().filter_map(|item| match item {
        PositionedLayoutItem::GlyphRun(glyph_run) => Some(glyph_run),
        PositionedLayoutItem::InlineBox(_) => None,
    })
}

/// Draw a glyph run's glyphs in a single colour, dispatching bitmap-table glyphs (e.g. `sbix`)
/// to cached image draws while preserving exact glyph order.
#[allow(clippy::too_many_arguments)]
fn draw_glyph_run_hybrid(
    scene: &mut impl PaintScene,
    glyph_run: &GlyphRun<'_, TextBrush>,
    color: Color,
    transform: Affine,
    pixel_snap: GlyphPixelSnap,
    cut: Option<Cut>,
    custom_bitmap_glyph_cache: Option<&mut BitmapGlyphCache>,
    vector_glyphs_scratch: &mut Vec<anyrender::Glyph>,
) {
    let run = glyph_run.run();
    let font_size = run.font_size();
    // Zero-size text is invisible, but hinting can give its glyphs ink. Fully
    // transparent text is skipped too: backends draw color (emoji) glyphs opaque.
    if font_size <= 0.0 || color.components[3] <= 0.0 {
        return;
    }

    let font = run.font();
    let font_blob = font.data.as_ref();
    let face_index = font.index;
    let parsed_face = ttf_parser::Face::parse(font_blob, face_index).ok();
    let has_raster_tables = parsed_face
        .as_ref()
        .map(|f| {
            let tables = f.tables();
            tables.sbix.is_some()
                || tables.cbdt.is_some()
                || tables.ebdt.is_some()
                || tables.bdat.is_some()
        })
        .unwrap_or(false);

    if !has_raster_tables {
        draw_glyph_run(scene, glyph_run, color, transform, pixel_snap, cut);
        return;
    }

    let glyph_xform = run
        .synthesis()
        .skew()
        .map(|angle| Affine::skew(-angle.to_radians().tan() as f64, 0.0));

    let embolden = if FONT_EMBOLDEN_ENABLED {
        font_embolden(font_size as f64, color, transform)
    } else {
        kurbo::Vec2::default()
    };

    let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());
    let font_key = font.data.id();
    let target_ppem = font_size.round().max(1.0) as u16;
    vector_glyphs_scratch.clear();
    let mut custom_cache = custom_bitmap_glyph_cache;

    let mut pen = glyph_run.offset();
    for glyph in glyph_run.positioned_glyphs() {
        let start = pen;
        pen += glyph.advance;
        if cut.is_some_and(|cut| cut.hides(start, pen)) {
            continue;
        }
        let glyph_id = glyph.id as u16;
        let raster_glyph = extract_raster_glyph(font_blob, face_index, glyph_id, target_ppem);
        if let Some(raster_glyph) = raster_glyph {
            // Flush preceding vector glyphs to preserve exact draw order
            if !vector_glyphs_scratch.is_empty() {
                scene.draw_glyphs(
                    font,
                    font_size,
                    pixel_snap,
                    normalized_coords,
                    embolden,
                    Fill::NonZero,
                    &anyrender::Paint::from(color),
                    1.0,
                    transform,
                    glyph_xform,
                    vector_glyphs_scratch.iter().copied(),
                    AntiAliasing::Enabled,
                );
                vector_glyphs_scratch.clear();
            }

            let key = BitmapCacheKey {
                font_key,
                face_index,
                glyph_id,
                strike_ppem: raster_glyph.strike_ppem,
            };

            let maybe_image = if let Some(cache) = custom_cache.as_deref_mut() {
                cache.get_or_decode(key, &raster_glyph.data)
            } else {
                let mut global = BitmapGlyphCache::global().lock().unwrap();
                global.get_or_decode(key, &raster_glyph.data)
            };

            if let Some(image_data) = maybe_image {
                let (placement_transform, _bounds) =
                    compute_bitmap_placement_transform(glyph.x, glyph.y, font_size, &raster_glyph);
                let glyph_transform = transform * placement_transform;
                scene.draw_image((&image_data).into(), glyph_transform);
            }
        } else {
            vector_glyphs_scratch.push(anyrender::Glyph {
                id: glyph.id as _,
                x: glyph.x,
                y: glyph.y,
            });
        }
    }

    // Flush remaining trailing vector glyphs
    if !vector_glyphs_scratch.is_empty() {
        scene.draw_glyphs(
            font,
            font_size,
            pixel_snap,
            normalized_coords,
            embolden,
            Fill::NonZero,
            &anyrender::Paint::from(color),
            1.0,
            transform,
            glyph_xform,
            vector_glyphs_scratch.iter().copied(),
            AntiAliasing::Enabled,
        );
        vector_glyphs_scratch.clear();
    }
}

/// Draw a glyph run's glyphs in a single colour.
pub(crate) fn draw_glyph_run(
    scene: &mut impl PaintScene,
    glyph_run: &GlyphRun<'_, TextBrush>,
    color: Color,
    transform: Affine,
    pixel_snap: GlyphPixelSnap,
    cut: Option<Cut>,
) {
    let run = glyph_run.run();
    let font_size = run.font_size();
    // Zero-size text is invisible, but hinting can give its glyphs ink. Fully
    // transparent text is skipped too: backends draw color (emoji) glyphs opaque.
    if font_size <= 0.0 || color.components[3] <= 0.0 {
        return;
    }
    let glyph_xform = run
        .synthesis()
        .skew()
        .map(|angle| Affine::skew(-angle.to_radians().tan() as f64, 0.0));

    let embolden = if FONT_EMBOLDEN_ENABLED {
        font_embolden(font_size as f64, color, transform)
    } else {
        kurbo::Vec2::default()
    };

    let normalized_coords: &[i16] = bytemuck::cast_slice(run.normalized_coords());
    // Truncated line: keep the glyphs on the kept side of the cut. This compares
    // the pen position rather than `glyph.x` so that a glyph's own offset (e.g. a
    // combining mark) cannot move it across the cut independently of its cluster.
    let mut pen = glyph_run.offset();
    scene.draw_glyphs(
        run.font(),
        font_size,
        pixel_snap,
        normalized_coords,
        embolden,
        Fill::NonZero,
        &anyrender::Paint::from(color),
        1.0,
        transform,
        glyph_xform,
        glyph_run.positioned_glyphs().filter_map(move |glyph| {
            let start = pen;
            pen += glyph.advance;
            if cut.is_some_and(|cut| cut.hides(start, pen)) {
                return None;
            }
            Some(anyrender::Glyph {
                id: glyph.id as _,
                x: glyph.x,
                y: glyph.y,
            })
        }),
        AntiAliasing::Enabled,
    );
}

/// The layout-space box covered by a glyph run: its advance horizontally and the font's
/// ascent/descent vertically.
pub(crate) fn glyph_run_rect(glyph_run: &GlyphRun<'_, TextBrush>) -> Rect {
    let metrics = glyph_run.run().font_metrics();
    let x0 = glyph_run.offset() as f64;
    let x1 = x0 + glyph_run.advance() as f64;
    let baseline = glyph_run.baseline() as f64;
    let y0 = baseline - metrics.ascent as f64;
    let y1 = baseline + metrics.descent as f64;
    Rect::new(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
}

/// Draw selection highlight rectangles for the given byte range in a layout.
/// Uses Parley's Selection type for accurate geometry calculation.
pub fn draw_text_selection(
    scene: &mut impl PaintScene,
    layout: &Layout<TextBrush>,
    transform: Affine,
    selection_start: usize,
    selection_end: usize,
) {
    let anchor = Cursor::from_byte_index(layout, selection_start, Affinity::Downstream);
    let focus = Cursor::from_byte_index(layout, selection_end, Affinity::Downstream);
    let selection = Selection::new(anchor, focus);

    selection.geometry_with(layout, |rect, _line_idx| {
        let rect = kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
        scene.fill(
            Fill::NonZero,
            transform,
            SELECTION_COLOR,
            None,
            &rect,
            AntiAliasing::Enabled,
        );
    });
}

/// Approximates macOS font smoothing (stem dilation). CoreGraphics dilates each side by an amount
/// in device pixels that grows with the device ppem up to 0.3px (fitted to Safari's ink at 9-72px
/// and 1x-3x scale), and keeps dilating at large sizes, so there is no ppem cutoff. glifo applies
/// the embolden in user units, so the device amounts are divided by the transform's scale.
fn font_embolden(font_size: f64, color: Color, transform: Affine) -> kurbo::Vec2 {
    const MAX_DEVICE_EMBOLDEN: f64 = 0.3;
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let (scale_x, scale_y) = (a.hypot(b), c.hypot(d));
    let device_ppem = font_size * (a * d - b * c).abs().sqrt();
    if scale_x == 0.0 || scale_y == 0.0 || !device_ppem.is_finite() {
        return kurbo::Vec2::default();
    }
    let fs = device_ppem * embolden_scale(color);
    kurbo::Vec2::new(
        (0.0121 * fs).min(MAX_DEVICE_EMBOLDEN) / scale_x,
        (0.015125 * fs).min(MAX_DEVICE_EMBOLDEN) / scale_y,
    )
}

/// Scales Pathfinder's stem-darkening factors by the text's relative luminance. CoreText
/// dilates light text more than dark text; the points are fitted to Safari's ink for text
/// colours from black to white on black and white backgrounds.
fn embolden_scale(color: Color) -> f64 {
    const POINTS: [(f64, f64); 4] = [(0.1, 0.5), (0.125, 0.72), (0.35, 0.72), (1.0, 1.3)];
    let lum = color.discard_alpha().relative_luminance() as f64;
    let mut prev = POINTS[0];
    if lum <= prev.0 {
        return prev.1;
    }
    for point in &POINTS[1..] {
        if lum <= point.0 {
            return prev.1 + (point.1 - prev.1) * (lum - prev.0) / (point.0 - prev.0);
        }
        prev = *point;
    }
    prev.1
}

#[cfg(test)]
mod tests {
    use super::*;
    use parley::LayoutContext;
    use parley::style::{FontStyle, StyleProperty};

    struct GlyphTransformRecorder(Vec<Option<Affine>>);
    impl anyrender::RenderContext for GlyphTransformRecorder {}
    impl anyrender::PaintScene for GlyphTransformRecorder {
        fn reset(&mut self) {
            self.0.clear();
        }
        fn push_layer(
            &mut self,
            _: peniko::Fill,
            _: impl Into<peniko::BlendMode>,
            _: f32,
            _: Affine,
            _: &impl kurbo::Shape,
            _: Option<std::sync::Arc<anyrender::Filter>>,
            _: Option<std::sync::Arc<anyrender::Filter>>,
        ) {
        }
        fn push_clip_layer(&mut self, _: peniko::Fill, _: Affine, _: &impl kurbo::Shape) {}
        fn push_mask_layer(
            &mut self,
            _: peniko::Fill,
            _: anyrender::MaskMode,
            _: Affine,
            _: &impl kurbo::Shape,
        ) {
        }
        fn pop_layer(&mut self) {}
        fn stroke<'a>(
            &mut self,
            _: &kurbo::Stroke,
            _: Affine,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: Option<Affine>,
            _: &impl kurbo::Shape,
            _: AntiAliasing,
        ) {
        }
        fn fill<'a>(
            &mut self,
            _: peniko::Fill,
            _: Affine,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: Option<Affine>,
            _: &impl kurbo::Shape,
            _: AntiAliasing,
        ) {
        }
        fn draw_glyphs<'a, 's: 'a>(
            &'s mut self,
            _: &'a peniko::FontData,
            _: f32,
            _: GlyphPixelSnap,
            _: &'a [anyrender::NormalizedCoord],
            _: kurbo::Vec2,
            _: impl Into<peniko::StyleRef<'a>>,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: f32,
            _: Affine,
            glyph_transform: Option<Affine>,
            _: impl Iterator<Item = anyrender::Glyph> + Clone,
            _: AntiAliasing,
        ) {
            self.0.push(glyph_transform);
        }
        fn draw_box_shadow(
            &mut self,
            _: Affine,
            _: &anyrender::NonUniformRoundedRect,
            _: kurbo::Vec2,
            _: f64,
            _: f64,
            _: peniko::Color,
            _: anyrender::BoxShadowKind,
        ) {
        }
    }

    #[test]
    fn synthetic_italic_glyph_transform_skews_forward() {
        let font_data = include_bytes!("../../../blitz-dom/assets/moz-bullet-font.otf");
        let mut font_ctx = blitz_dom::build_single_font_ctx(font_data);
        let mut layout_ctx = LayoutContext::new();
        let mut builder = layout_ctx.ranged_builder(&mut font_ctx, "\u{2022}", 1.0, true);
        builder.push_default(StyleProperty::FontStyle(FontStyle::Italic));
        builder.push_default(StyleProperty::Brush(TextBrush::default()));
        let mut layout = builder.build("\u{2022}");
        layout.break_all_lines(None);

        let mut recorder = GlyphTransformRecorder(Vec::new());
        for line in layout.lines() {
            for run in glyph_runs(&line) {
                draw_glyph_run(
                    &mut recorder,
                    &run,
                    Color::BLACK,
                    Affine::IDENTITY,
                    default_glyph_pixel_snap(),
                    None,
                );
            }
        }

        assert_eq!(recorder.0.len(), 1);
        let glyph_xform = recorder.0[0].expect("synthetic italic should emit glyph_transform");
        let coeffs = glyph_xform.as_coeffs();
        assert!(
            coeffs[2] < 0.0,
            "synthetic italic horizontal shear coeff must be negative in Y-down coordinates to lean right: got {}",
            coeffs[2]
        );
    }

    struct GlyphSnapCall {
        glyph_count: usize,
        pixel_snap: GlyphPixelSnap,
    }

    struct GlyphSnapRecorder(Vec<GlyphSnapCall>);
    impl anyrender::RenderContext for GlyphSnapRecorder {}
    impl anyrender::PaintScene for GlyphSnapRecorder {
        fn reset(&mut self) {
            self.0.clear();
        }
        fn push_layer(
            &mut self,
            _: peniko::Fill,
            _: impl Into<peniko::BlendMode>,
            _: f32,
            _: Affine,
            _: &impl kurbo::Shape,
            _: Option<std::sync::Arc<anyrender::Filter>>,
            _: Option<std::sync::Arc<anyrender::Filter>>,
        ) {
        }
        fn push_clip_layer(&mut self, _: peniko::Fill, _: Affine, _: &impl kurbo::Shape) {}
        fn push_mask_layer(
            &mut self,
            _: peniko::Fill,
            _: anyrender::MaskMode,
            _: Affine,
            _: &impl kurbo::Shape,
        ) {
        }
        fn pop_layer(&mut self) {}
        fn stroke<'a>(
            &mut self,
            _: &kurbo::Stroke,
            _: Affine,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: Option<Affine>,
            _: &impl kurbo::Shape,
            _: AntiAliasing,
        ) {
        }
        fn fill<'a>(
            &mut self,
            _: peniko::Fill,
            _: Affine,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: Option<Affine>,
            _: &impl kurbo::Shape,
            _: AntiAliasing,
        ) {
        }
        fn draw_glyphs<'a, 's: 'a>(
            &'s mut self,
            _: &'a peniko::FontData,
            _: f32,
            pixel_snap: GlyphPixelSnap,
            _: &'a [anyrender::NormalizedCoord],
            _: kurbo::Vec2,
            _: impl Into<peniko::StyleRef<'a>>,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: f32,
            _: Affine,
            _: Option<Affine>,
            glyphs: impl Iterator<Item = anyrender::Glyph> + Clone,
            _: AntiAliasing,
        ) {
            self.0.push(GlyphSnapCall {
                glyph_count: glyphs.count(),
                pixel_snap,
            });
        }
        fn draw_box_shadow(
            &mut self,
            _: Affine,
            _: &anyrender::NonUniformRoundedRect,
            _: kurbo::Vec2,
            _: f64,
            _: f64,
            _: peniko::Color,
            _: anyrender::BoxShadowKind,
        ) {
        }
    }

    #[test]
    fn text_overflow_marker_paints_and_preserves_baseline_snap() {
        let font_data = include_bytes!("../../../blitz-dom/assets/moz-bullet-font.otf");
        let html = r#"<!doctype html>
            <html><body style="margin:0;">
                <div id="t" style="width: 80px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 16px;">
                    &#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;&#x2022;
                </div>
            </body></html>"#;
        let mut doc = blitz_html::HtmlDocument::from_html(
            html,
            blitz_dom::DocumentConfig {
                font_ctx: Some(blitz_dom::build_single_font_ctx(font_data)),
                viewport: Some(blitz_traits::shell::Viewport::new(
                    400,
                    200,
                    1.0,
                    blitz_traits::shell::ColorScheme::Light,
                )),
                ..Default::default()
            },
        );
        doc.resolve_at_time_origin();

        let div_id = doc.query_selector("#t").unwrap().unwrap();
        let text_layout = doc
            .get_node(div_id)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();
        let overflow = text_layout
            .overflow
            .as_deref()
            .expect("narrow .truncate element must have TextOverflowLayout");
        let line0 = text_layout.layout.get(0).unwrap();
        let total_glyphs: usize = glyph_runs(&line0)
            .map(|r| r.positioned_glyphs().count())
            .sum();
        let cut = blitz_dom::text_overflow::resolve(
            overflow,
            &text_layout.layout,
            &overflow.lines[0],
            &line0,
            0.0,
        )
        .expect("cut must resolve");
        let cuts = [(0usize, cut)];

        for snap in [default_glyph_pixel_snap(), GlyphPixelSnap::None] {
            let mut recorder = GlyphSnapRecorder(Vec::new());
            let mut ctx = DrawTextContext::default();
            stroke_text_with_overflow(
                &mut recorder,
                text_layout.layout.lines(),
                &doc,
                Affine::IDENTITY,
                TextPaintOptions {
                    scale: 1.0,
                    brush_override: None,
                    pixel_snap: snap,
                },
                div_id,
                &mut ctx,
                Some((overflow, &cuts)),
                None,
            );
            assert!(
                recorder.0.len() >= 2,
                "expected truncated text run(s) plus ellipsis marker run"
            );
            let marker_call = recorder.0.last().unwrap();
            assert!(marker_call.glyph_count >= 1, "marker must emit glyph(s)");
            assert_eq!(
                marker_call.pixel_snap, snap,
                "ellipsis marker must preserve GlyphPixelSnap"
            );
            let kept_text_glyphs: usize = recorder.0[..recorder.0.len() - 1]
                .iter()
                .map(|c| c.glyph_count)
                .sum();
            assert!(
                kept_text_glyphs < total_glyphs,
                "truncated text must drop overflowing glyphs ({kept_text_glyphs} < {total_glyphs})"
            );
        }
    }

    #[test]
    fn line_clamp_paints_only_visible_lines_and_preserves_baseline_snap() {
        let font_data = include_bytes!("../../../blitz-dom/assets/moz-bullet-font.otf");
        // Separate bullet words with spaces so Parley wraps across 4 lines inside 60px.
        let html = r#"<!doctype html>
            <html><body style="margin:0;">
                <div id="c" style="width: 60px; font-size: 16px; line-height: 20px; overflow: hidden; display: -webkit-box; -webkit-box-orient: vertical; -webkit-line-clamp: 2;">
                    &#x2022;&#x2022; &#x2022;&#x2022; &#x2022;&#x2022; &#x2022;&#x2022; &#x2022;&#x2022; &#x2022;&#x2022; &#x2022;&#x2022; &#x2022;&#x2022;
                </div>
            </body></html>"#;
        let mut doc = blitz_html::HtmlDocument::from_html(
            html,
            blitz_dom::DocumentConfig {
                font_ctx: Some(blitz_dom::build_single_font_ctx(font_data)),
                viewport: Some(blitz_traits::shell::Viewport::new(
                    400,
                    200,
                    1.0,
                    blitz_traits::shell::ColorScheme::Light,
                )),
                ..Default::default()
            },
        );
        doc.resolve_at_time_origin();

        let div_id = doc.query_selector("#c").unwrap().unwrap();
        let text_layout = doc
            .get_node(div_id)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();
        assert!(
            text_layout.layout.lines().count() >= 3,
            "fixture must wrap to >= 3 lines"
        );
        let clamp = text_layout
            .line_clamp
            .as_deref()
            .expect("clamped element must have LineClampLayout");
        assert_eq!(clamp.max_lines, 2);
        assert!(clamp.ellipsis.is_some());

        for snap in [default_glyph_pixel_snap(), GlyphPixelSnap::None] {
            let mut recorder = GlyphSnapRecorder(Vec::new());
            let mut ctx = DrawTextContext::default();
            stroke_text_with_overflow(
                &mut recorder,
                text_layout.layout.lines(),
                &doc,
                Affine::IDENTITY,
                TextPaintOptions {
                    scale: 1.0,
                    brush_override: None,
                    pixel_snap: snap,
                },
                div_id,
                &mut ctx,
                None,
                Some(clamp),
            );
            // Line 0 text run + line 1 text run + line 1 clamp ellipsis marker = 3 calls
            // (lines >= 2 must NOT be painted).
            assert_eq!(
                recorder.0.len(),
                3,
                "expected 2 visible line runs plus 1 block ellipsis marker run"
            );
            assert!(
                recorder.0.iter().all(|c| c.pixel_snap == snap),
                "all clamped text and ellipsis runs must preserve GlyphPixelSnap"
            );
        }
    }

    #[derive(Default)]
    struct PaintColorRecorder {
        glyph_colors: Vec<Color>,
        fill_colors: Vec<Color>,
    }
    impl anyrender::RenderContext for PaintColorRecorder {}
    impl anyrender::PaintScene for PaintColorRecorder {
        fn reset(&mut self) {
            self.glyph_colors.clear();
            self.fill_colors.clear();
        }
        fn push_layer(
            &mut self,
            _: peniko::Fill,
            _: impl Into<peniko::BlendMode>,
            _: f32,
            _: Affine,
            _: &impl kurbo::Shape,
            _: Option<std::sync::Arc<anyrender::Filter>>,
            _: Option<std::sync::Arc<anyrender::Filter>>,
        ) {
        }
        fn push_clip_layer(&mut self, _: peniko::Fill, _: Affine, _: &impl kurbo::Shape) {}
        fn push_mask_layer(
            &mut self,
            _: peniko::Fill,
            _: anyrender::MaskMode,
            _: Affine,
            _: &impl kurbo::Shape,
        ) {
        }
        fn pop_layer(&mut self) {}
        fn stroke<'a>(
            &mut self,
            _: &kurbo::Stroke,
            _: Affine,
            _: impl Into<anyrender::PaintRef<'a>>,
            _: Option<Affine>,
            _: &impl kurbo::Shape,
            _: AntiAliasing,
        ) {
        }
        fn fill<'a>(
            &mut self,
            _: peniko::Fill,
            _: Affine,
            brush: impl Into<anyrender::PaintRef<'a>>,
            _: Option<Affine>,
            _: &impl kurbo::Shape,
            _: AntiAliasing,
        ) {
            if let anyrender::PaintRef::Solid(color) = brush.into() {
                self.fill_colors.push(color);
            }
        }
        fn draw_glyphs<'a, 's: 'a>(
            &'s mut self,
            _: &'a peniko::FontData,
            _: f32,
            _: GlyphPixelSnap,
            _: &'a [anyrender::NormalizedCoord],
            _: kurbo::Vec2,
            _: impl Into<peniko::StyleRef<'a>>,
            brush: impl Into<anyrender::PaintRef<'a>>,
            _: f32,
            _: Affine,
            _: Option<Affine>,
            _: impl Iterator<Item = anyrender::Glyph> + Clone,
            _: AntiAliasing,
        ) {
            if let anyrender::PaintRef::Solid(color) = brush.into() {
                self.glyph_colors.push(color);
            }
        }
        fn draw_box_shadow(
            &mut self,
            _: Affine,
            _: &anyrender::NonUniformRoundedRect,
            _: kurbo::Vec2,
            _: f64,
            _: f64,
            _: peniko::Color,
            _: anyrender::BoxShadowKind,
        ) {
        }
    }

    #[test]
    fn inline_span_opacity_accumulates_without_doubling_inline_root() {
        let font_data = include_bytes!("../../../blitz-dom/assets/moz-bullet-font.otf");
        let html = r#"<!doctype html>
            <html><body style="margin:0;">
                <div id="root" style="opacity: 0.5; color: rgb(255, 0, 0); font-size: 16px;">&#x2022;<span id="zero" style="opacity: 0; background: rgb(0, 255, 0); text-decoration: underline; text-shadow: 1px 1px rgb(0, 0, 255);">&#x2022;</span><span id="half" style="opacity: 0.5; background: rgb(0, 255, 0); text-decoration: underline; text-shadow: 1px 1px rgb(0, 0, 255);">&#x2022;</span><span style="opacity: 0.5;"><span id="nested" style="opacity: 0.5; background: rgb(0, 0, 255);">&#x2022;</span></span></div>
            </body></html>"#;
        let mut doc = blitz_html::HtmlDocument::from_html(
            html,
            blitz_dom::DocumentConfig {
                font_ctx: Some(blitz_dom::build_single_font_ctx(font_data)),
                viewport: Some(blitz_traits::shell::Viewport::new(
                    400,
                    200,
                    1.0,
                    blitz_traits::shell::ColorScheme::Light,
                )),
                ..Default::default()
            },
        );
        doc.resolve_at_time_origin();

        let root_id = doc.query_selector("#root").unwrap().unwrap();
        let zero_id = doc.query_selector("#zero").unwrap().unwrap();
        let half_id = doc.query_selector("#half").unwrap().unwrap();
        let nested_id = doc.query_selector("#nested").unwrap().unwrap();

        assert_eq!(accumulated_inline_opacity(&doc, root_id, root_id), 1.0);
        assert_eq!(accumulated_inline_opacity(&doc, zero_id, root_id), 0.0);
        assert!((accumulated_inline_opacity(&doc, half_id, root_id) - 0.5).abs() < 1e-6);
        assert!((accumulated_inline_opacity(&doc, nested_id, root_id) - 0.25).abs() < 1e-6);

        let text_layout = doc
            .get_node(root_id)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();

        // Inline backgrounds: `#zero` skipped, `#half` gets 0.5 alpha, `#nested` gets 0.25 alpha.
        let mut bg_recorder = PaintColorRecorder::default();
        draw_inline_backgrounds(
            &mut bg_recorder,
            text_layout.layout.lines(),
            &doc,
            Affine::IDENTITY,
            root_id,
        );
        assert_eq!(
            bg_recorder.fill_colors.len(),
            2,
            "expected only #half and #nested inline backgrounds (#zero must be skipped)"
        );
        assert!(
            (bg_recorder.fill_colors[0].components[3] - 0.5).abs() < 1e-6,
            "expected #half background alpha 0.5, got {}",
            bg_recorder.fill_colors[0].components[3]
        );
        assert!(
            (bg_recorder.fill_colors[1].components[3] - 0.25).abs() < 1e-6,
            "expected #nested background alpha 0.25, got {}",
            bg_recorder.fill_colors[1].components[3]
        );

        // Text glyphs, shadows, and decorations:
        // - `#zero` must emit 0 glyph draws, 0 shadow draws, and 0 decoration fills
        // - `#root` own text must keep alpha 1.0 (inline root opacity is applied by `draw_node`)
        // - `#half` must halve text fill, text shadow, and decoration alpha to 0.5
        // - `#nested` must accumulate nested inline opacities to 0.25
        let mut text_recorder = PaintColorRecorder::default();
        let mut ctx = DrawTextContext::default();
        stroke_text(
            &mut text_recorder,
            text_layout.layout.lines(),
            &doc,
            Affine::IDENTITY,
            1.0,
            root_id,
            &mut ctx,
        );

        // Pass 2 (shadow for #half) + Pass 3 (root @ 1.0, #half @ 0.5, #nested @ 0.25) = 4 draws.
        assert_eq!(
            text_recorder.glyph_colors.len(),
            4,
            "expected 1 shadow + 3 visible glyph draws (#zero skipped), got {:?}",
            text_recorder.glyph_colors
        );
        // Shadow draw (blue, alpha 0.5)
        assert!(
            text_recorder.glyph_colors[0].components[2] > 0.9
                && (text_recorder.glyph_colors[0].components[3] - 0.5).abs() < 1e-6,
            "expected #half shadow blue @ 0.5 alpha, got {:?}",
            text_recorder.glyph_colors[0]
        );
        // Root direct text (red, alpha 1.0 — NOT doubled by #root's opacity: 0.5)
        assert!(
            text_recorder.glyph_colors[1].components[0] > 0.9
                && (text_recorder.glyph_colors[1].components[3] - 1.0).abs() < 1e-6,
            "expected #root text red @ 1.0 alpha, got {:?}",
            text_recorder.glyph_colors[1]
        );
        // #half text (red, alpha 0.5)
        assert!(
            text_recorder.glyph_colors[2].components[0] > 0.9
                && (text_recorder.glyph_colors[2].components[3] - 0.5).abs() < 1e-6,
            "expected #half text red @ 0.5 alpha, got {:?}",
            text_recorder.glyph_colors[2]
        );
        // #nested text (red, alpha 0.25)
        assert!(
            text_recorder.glyph_colors[3].components[0] > 0.9
                && (text_recorder.glyph_colors[3].components[3] - 0.25).abs() < 1e-6,
            "expected #nested text red @ 0.25 alpha, got {:?}",
            text_recorder.glyph_colors[3]
        );

        // Decorations: 1 shadow underline (blue @ 0.5) + 1 underline for #half (red @ 0.5); #zero skipped.
        assert_eq!(
            text_recorder.fill_colors.len(),
            2,
            "expected 1 shadow decoration + 1 #half decoration (#zero skipped), got {:?}",
            text_recorder.fill_colors
        );
        assert!(
            text_recorder.fill_colors[0].components[2] > 0.9
                && (text_recorder.fill_colors[0].components[3] - 0.5).abs() < 1e-6,
            "expected #half shadow decoration blue @ 0.5 alpha, got {:?}",
            text_recorder.fill_colors[0]
        );
        assert!(
            text_recorder.fill_colors[1].components[0] > 0.9
                && (text_recorder.fill_colors[1].components[3] - 0.5).abs() < 1e-6,
            "expected #half decoration red @ 0.5 alpha, got {:?}",
            text_recorder.fill_colors[1]
        );
    }
}
