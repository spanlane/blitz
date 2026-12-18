use blitz_traits::node_id::NodeId;
use std::{range, sync::Arc};
use style::logical_geometry::WritingMode;
use style::properties::ComputedValues;
use stylo_taffy::CopyStyleGetters;

use atomic_refcell::AtomicRefCell;
use markup5ever::local_name;
use style::properties::style_structs::Border;
use style::servo_arc::Arc as ServoArc;
use style::typed_om::NumericBaseType;
use style::values::computed::calc::CalcPercentageLeaf;
use style::values::computed::length_percentage::{
    CalcLengthPercentage, CalcNode, ComputedLeaf, Unpacked as UnpackedLengthPercentage,
};
use style::values::computed::{Length, LengthPercentage};
use style::values::generics::Optional;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::{
    Atom, computed_values::border_collapse::T as BorderCollapse,
    computed_values::caption_side::T as CaptionSide,
    computed_values::table_layout::T as TableLayout, values::computed::BorderStyle,
};
use style_traits::values::specified::AllowedNumericType;
use taffy::{
    CalcHandle, DetailedGridInfo, LayoutPartialTree as _, ResolveOrZero, TrackSizingFunction,
    style_helpers,
};

use crate::BaseDocument;
use crate::layout::LayoutPassState;

use super::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use super::resolve_calc_value;

pub struct TableTreeWrapper<'a, 'doc> {
    pub(crate) doc: &'a mut LayoutPassState<'doc>,
    pub(crate) ctx: Arc<TableContext>,
}

// Deliberately not `Clone`: `style` may hold raw pointers into `calc_values`.
#[derive(Debug)]
pub struct TableContext {
    pub style: taffy::Style<Atom>,
    pub cells: Vec<TableCell>,
    /// Absolutely positioned descendants of the table's row groups and rows (and of the
    /// table itself). They take no part in the table grid.
    pub oof_children: Vec<(NodeId, taffy::Position)>,
    pub rows: Vec<TableRow>,
    pub columns: Vec<TableColumn>,
    pub computed_grid_info: AtomicRefCell<Option<DetailedGridInfo<Atom>>>,
    pub border_style: Option<ServoArc<Border>>,
    pub border_collapse: BorderCollapse,
    /// Number of top `table-caption` boxes, which occupy the leading rows of the grid.
    pub top_caption_count: u16,
    /// Backing storage for `calc()` track sizes synthesised by the table layout code.
    /// Taffy stores calc values as raw pointers, so these must outlive the `style`.
    #[allow(dead_code)]
    calc_values: Vec<LengthPercentage>,
}

// #[derive(Debug, Clone, Eq, PartialEq)]
// pub enum TableItemKind {
//     Row,
//     Cell,
// }

#[derive(Debug, Clone)]
pub struct TableCell {
    // kind: TableItemKind,
    pub node_id: NodeId,
    /// Non-table-internal children grouped into this anonymous `table-cell` per
    /// CSS 2.1 §17.2.1. Empty for explicit `display: table-cell` elements.
    anon_children: Vec<NodeId>,
    /// Whether this anonymous cell originated in an anonymous row (at `table` or
    /// row-group level) with no active `rowspan` from earlier rows, so it should
    /// span all columns (`1 / -1`) if it is the sole cell in its row.
    span_full_row: bool,
    /// Index (into `TableContext::rows`) of the row the cell originates in
    pub row: u16,
    /// Index of the column the cell originates in
    pub column: u16,
    style: taffy::Style<Atom>,
}

#[derive(Debug, Clone)]
struct TableCaption {
    node_id: NodeId,
    style: taffy::Style<Atom>,
    caption_side: CaptionSide,
}

/// The enclosing table container kind while walking table descendants per CSS 2.1 §17.2.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableContainerKind {
    Table,
    RowGroup,
    Row,
}

/// Tracks open anonymous table objects for contiguous runs of non-table-internal
/// (or orphaned `table-cell`) siblings within a table container.
#[derive(Debug, Default)]
struct AnonymousRunState {
    /// Index into `TableContext::cells` of the currently open anonymous `table-cell`.
    open_anon_cell: Option<usize>,
    /// Whether an anonymous `table-row` is currently open at the `Table` or `RowGroup` level.
    open_anon_row: bool,
}

impl AnonymousRunState {
    fn close_cell(&mut self) {
        self.open_anon_cell = None;
    }

    fn close(&mut self) {
        self.open_anon_cell = None;
        self.open_anon_row = false;
    }
}

/// Start an anonymous `table-row` per CSS 2.1 §17.2.1 and return whether no earlier
/// row currently has an active `rowspan` overlapping this row.
fn start_anonymous_row(row: &mut u16, cursor: &mut ColumnCursor, rows: &mut Vec<TableRow>) -> bool {
    let has_active_rowspan = cursor.rowspans.iter().any(|&r| r > 0);
    *row += 1;
    cursor.start_row();
    rows.push(TableRow {
        node_id: NodeId::default(),
        group: None,
        height: None,
        is_constrained: false,
    });
    !has_active_rowspan
}

/// Tracks the current column position while walking the table's cells, so that
/// cells are assigned the same columns Taffy's dense auto-placement will give them
/// (skipping columns still occupied by rowspan cells from earlier rows).
#[derive(Debug, Default)]
struct ColumnCursor {
    /// The column the next cell in the current row will be placed in
    col: u16,
    /// The total number of columns seen so far
    num_columns: u16,
    /// For each column, the number of further rows it is occupied by a rowspan cell
    rowspans: Vec<u16>,
}

impl ColumnCursor {
    fn start_row(&mut self) {
        self.col = 0;
        for remaining in self.rowspans.iter_mut() {
            *remaining = remaining.saturating_sub(1);
        }
    }

    /// Advance past occupied columns, returning the column of the next cell
    fn next_free(&mut self) -> u16 {
        while self.rowspans.get(self.col as usize).is_some_and(|r| *r > 0) {
            self.col += 1;
        }
        self.col
    }

    fn place(&mut self, colspan: u16, rowspan: u16) {
        let end = self.col + colspan;
        if self.rowspans.len() < end as usize {
            self.rowspans.resize(end as usize, 0);
        }
        for remaining in &mut self.rowspans[self.col as usize..end as usize] {
            *remaining = rowspan - 1;
        }
        self.col = end;
        self.num_columns = self.num_columns.max(end);
    }
}

#[derive(Debug, Clone)]
pub struct TableColumn {
    pub node_id: NodeId,
    /// The column group (if any) that contains the column
    pub group: Option<NodeId>,
}

#[derive(Debug, Clone)]
pub struct TableRow {
    // kind: TableItemKind,
    pub node_id: NodeId,
    /// The row group (if any) that contains the row
    pub group: Option<NodeId>,
    /// The row's specified `height`, if it is a length
    pub height: Option<f32>,
    /// Whether the row or any cell originating in it (and spanning only this row) has a
    /// specified length `height`. Such rows do not receive excess table height when there
    /// are unconstrained rows to receive it instead.
    pub is_constrained: bool,
}

/// The used width of one border side: border widths are not adjusted for
/// border-style in computed styles, so a border with `none`/`hidden` style
/// must be treated as zero-width.
/// The writing mode the table's grid runs in (the table's own)
#[cfg_attr(not(feature = "writing-mode"), allow(unused_variables))]
fn table_wm(doc: &BaseDocument, table_root_node_id: NodeId) -> WritingMode {
    #[cfg(feature = "writing-mode")]
    {
        if doc.try_root_element().map(|root| root.id) == Some(table_root_node_id) {
            doc.root_layout_wm(table_root_node_id)
        } else {
            doc.nodes[table_root_node_id].writing_mode()
        }
    }
    #[cfg(not(feature = "writing-mode"))]
    {
        WritingMode::empty()
    }
}

/// Convert a table part's style into the table's writing mode
fn table_taffy_style(style: &ComputedValues, table_wm: WritingMode) -> taffy::Style<Atom> {
    stylo_taffy::to_taffy_style_in(style, table_wm)
}

fn side_width(width: app_units::Au, style: BorderStyle) -> f32 {
    if style.none_or_hidden() {
        0.0
    } else {
        width.to_f32_px()
    }
}

/// Build a `calc(<percent> + <length>)` track sizing function. The calc value is
/// boxed and stored in `calc_values` so that the raw pointer Taffy holds stays valid.
fn percent_plus_length(
    calc_values: &mut Vec<LengthPercentage>,
    percent: f32,
    length: f32,
) -> TrackSizingFunction {
    let node = CalcNode::Sum(
        vec![
            CalcNode::Leaf(ComputedLeaf::Percentage(CalcPercentageLeaf::new(
                percent,
                Optional::Some(NumericBaseType::Length),
            ))),
            CalcNode::Leaf(ComputedLeaf::Length(Length::new(length))),
        ]
        .into(),
    );
    let value = LengthPercentage::new_calc(node, AllowedNumericType::NonNegative);
    let dim = match value.unpack() {
        UnpackedLengthPercentage::Calc(calc) => {
            let ptr = calc as *const CalcLengthPercentage as *const ();
            // SAFETY: the pointer targets the heap allocation owned by `value`, which
            // is kept alive by `calc_values` for as long as the TableContext exists.
            unsafe {
                taffy::Dimension::from_raw(taffy::CompactLength::calc(CalcHandle::from_ptr(ptr)))
            }
        }
        UnpackedLengthPercentage::Length(len) => style_helpers::length(len.px()),
        UnpackedLengthPercentage::Percentage(p) => style_helpers::percent(p.0),
    };
    calc_values.push(value);
    dim.into()
}

pub(crate) fn build_table_context(
    doc: &mut BaseDocument,
    table_root_node_id: NodeId,
) -> (TableContext, Vec<NodeId>) {
    let mut cells: Vec<TableCell> = Vec::new();
    let mut captions: Vec<TableCaption> = Vec::new();
    let mut oof_children: Vec<(NodeId, taffy::Position)> = Vec::new();
    let mut rows: Vec<TableRow> = Vec::new();
    let mut row = 0u16;
    let mut cursor = ColumnCursor::default();

    let wm = table_wm(doc, table_root_node_id);
    let root_node = &mut doc.nodes[table_root_node_id];

    let children = std::mem::take(&mut root_node.children);

    let Some(stylo_styles) = root_node.primary_styles() else {
        panic!("Ignoring table because it has no styles");
    };

    let mut style = table_taffy_style(&stylo_styles, wm);
    style.item_is_table = true;
    // Use `dense` row-flow so that each cell scans the row from its
    // leftmost column for the first free track. Without `dense`,
    // `place_definite_secondary_axis_item` keeps a per-item secondary
    // cursor across rows, which means cells in later rows do not
    // backfill columns freed up by rowspan cells from earlier rows.
    style.grid_auto_flow = taffy::GridAutoFlow::RowDense;
    style.grid_auto_columns = Vec::new();
    style.grid_auto_rows = Vec::new();

    // The fixed table layout algorithm only applies when the table has a non-auto width
    let is_fixed = match stylo_styles.clone_table_layout() {
        TableLayout::Fixed => !style.size.width.is_auto(),
        TableLayout::Auto => false,
    };

    let border_collapse = stylo_styles.clone_border_collapse();
    let border_spacing = stylo_styles.clone_border_spacing().0;

    drop(stylo_styles);

    let mut columns: Vec<TableColumn> = Vec::new();
    let mut column_sizes: Vec<taffy::TrackSizingFunction> = Vec::new();
    for child_id in children.iter().copied() {
        collect_columns(doc, child_id, wm, &mut columns, &mut column_sizes);
    }
    // Percentage column widths only take effect in the fixed table layout algorithm
    if !is_fixed {
        for column in column_sizes.iter_mut() {
            if column.max.into_raw().tag() == taffy::CompactLength::PERCENT_TAG {
                *column = style_helpers::auto();
            }
        }
    }
    let mut first_cell_border: Option<ServoArc<Border>> = None;
    // Percentage widths set on first-row cells: (column index, percentage, padding + border)
    let mut percent_columns: Vec<(u16, f32, f32)> = Vec::new();
    let mut calc_values: Vec<LengthPercentage> = Vec::new();
    // Header row groups are laid out before other rows, and footer row groups after
    let row_group_order = |doc: &BaseDocument, child_id: NodeId| -> u8 {
        let display = doc.nodes[child_id]
            .primary_styles()
            .map(|s| s.clone_display());
        match display.map(|d| d.inside()) {
            Some(DisplayInside::TableHeaderGroup) => 0,
            Some(DisplayInside::TableFooterGroup) => 2,
            _ => 1,
        }
    };
    for order in 0..3 {
        let mut run = AnonymousRunState::default();
        for child_id in children.iter().copied() {
            if row_group_order(doc, child_id) != order {
                run.close();
                continue;
            }
            collect_table_cells(
                doc,
                child_id,
                wm,
                is_fixed,
                border_collapse,
                TableContainerKind::Table,
                &mut run,
                &mut row,
                &mut cursor,
                &mut cells,
                &mut captions,
                &mut oof_children,
                &mut rows,
                &mut column_sizes,
                &mut first_cell_border,
                &mut percent_columns,
            );
        }
    }
    if cells.iter().any(|cell| cell.span_full_row) {
        let mut cells_in_row = vec![0usize; rows.len()];
        for cell in &cells {
            if let Some(count) = cells_in_row.get_mut(cell.row as usize) {
                *count += 1;
            }
        }
        for cell in &mut cells {
            if cell.span_full_row && cells_in_row.get(cell.row as usize) == Some(&1) {
                cell.style.grid_column = taffy::Line {
                    start: style_helpers::line(1),
                    end: style_helpers::line(-1),
                };
            }
        }
    }
    let remaining_column = if is_fixed {
        style_helpers::minmax(style_helpers::length(0.0), style_helpers::fr(1.0))
    } else {
        style_helpers::auto()
    };
    // Trailing `<col>` columns which contain no cells and have no definite width
    // (i.e. would be zero-width) are dropped, so they don't add border-spacing.
    while column_sizes.len() > cursor.num_columns as usize
        && column_sizes
            .last()
            .is_some_and(|c| c.min.into_raw().tag() == taffy::CompactLength::AUTO_TAG)
    {
        column_sizes.pop();
        columns.pop();
    }
    let num_columns = cursor
        .num_columns
        .max(column_sizes.len() as u16)
        .max(u16::from(!captions.is_empty()));
    column_sizes.resize(num_columns as usize, remaining_column);
    if is_fixed {
        // In the fixed table layout algorithm, percentage column widths resolve against
        // the table's content width minus the horizontal border-spacing between columns,
        // whereas Taffy resolves percentage tracks against the container's inner width
        // (from which only the outer border-spacing has been removed via padding). Fold
        // the inner border-spacing into the percentage using `calc(N% - N * spacing)`.
        let spacing_x = match border_collapse {
            BorderCollapse::Separate => border_spacing.width.px(),
            BorderCollapse::Collapse => 0.0,
        };
        let inner_spacing = spacing_x * num_columns.saturating_sub(1) as f32;
        let mut percent_track = |percent: f32, extra: f32| -> TrackSizingFunction {
            let extra = extra - percent * inner_spacing;
            if extra == 0.0 {
                style_helpers::percent(percent)
            } else {
                percent_plus_length(&mut calc_values, percent, extra)
            }
        };

        for column in column_sizes.iter_mut() {
            if column.max.is_auto() {
                *column = remaining_column;
            } else if column.max.into_raw().tag() == taffy::CompactLength::PERCENT_TAG {
                *column = percent_track(column.max.into_raw().value(), 0.0);
            }
        }

        // Percentage widths on cells apply to the cell's content box, so the
        // cell's horizontal padding and border must be added to the column width.
        for (col_idx, percent, extra) in percent_columns {
            if let Some(column) = column_sizes.get_mut(col_idx as usize) {
                *column = percent_track(percent, extra);
            }
        }
    }

    style.grid_template_columns = column_sizes.into_iter().map(|dim| dim.into()).collect();

    // CSS 2.1 §17.4: place `table-caption` boxes in their own grid rows spanning all
    // columns. `caption-side: top` captions occupy leading rows before table rows (shifting
    // table cell grid rows down), and `caption-side: bottom` captions occupy trailing rows.
    let top_caption_count = captions
        .iter()
        .filter(|c| c.caption_side == CaptionSide::Top)
        .count() as u16;
    let bottom_caption_count = (captions.len() as u16).saturating_sub(top_caption_count);
    if top_caption_count > 0 {
        for cell in cells.iter_mut() {
            if let taffy::GridPlacement::Line(line) = &cell.style.grid_row.start {
                let shifted = line.as_i16() + top_caption_count as i16;
                cell.style.grid_row.start = style_helpers::line(shifted);
            }
        }
    }
    let mut top_caption_row = 0i16;
    let mut bottom_caption_row = row + top_caption_count;
    for mut caption in captions {
        let caption_row = match caption.caption_side {
            CaptionSide::Top => {
                top_caption_row += 1;
                top_caption_row
            }
            CaptionSide::Bottom => {
                bottom_caption_row += 1;
                bottom_caption_row as i16
            }
        };
        caption.style.grid_row = taffy::Line {
            start: style_helpers::line(caption_row),
            end: style_helpers::span(1),
        };
        cells.push(TableCell {
            node_id: caption.node_id,
            anon_children: Vec::new(),
            span_full_row: false,
            // Sentinel indices outside `rows`/`columns` so `draw_table_row_backgrounds`
            // does not paint row or column backgrounds behind caption boxes.
            row: u16::MAX,
            column: u16::MAX,
            style: caption.style,
        });
    }

    // A row's `height` is a minimum: the row grows to fit the content of its cells.
    // Excess table height is distributed to unconstrained rows (via the stretching of
    // `auto` tracks) if there are any, and to all rows otherwise. So constrained rows
    // use a `max-content` (rather than `auto`) maximum when there are unconstrained rows.
    let has_unconstrained_rows = rows.iter().any(|row| !row.is_constrained);
    let caption_row_track: TrackSizingFunction =
        style_helpers::minmax(style_helpers::auto(), style_helpers::max_content());
    style.grid_template_rows = std::iter::repeat_n(
        taffy::GridTemplateComponent::Single(caption_row_track),
        top_caption_count as usize,
    )
    .chain(rows.iter().map(|row| {
        let min = match row.height {
            Some(height) => style_helpers::length(height),
            None => style_helpers::auto(),
        };
        let max = if row.is_constrained && has_unconstrained_rows {
            style_helpers::max_content()
        } else {
            style_helpers::auto()
        };
        style_helpers::minmax(min, max)
    }))
    .chain(std::iter::repeat_n(
        taffy::GridTemplateComponent::Single(caption_row_track),
        bottom_caption_count as usize,
    ))
    .collect();

    style.gap = match border_collapse {
        BorderCollapse::Separate => {
            // In the separated borders model, `border-spacing` also applies between
            // the table border and the outermost cells, in addition to between cells.
            let spacing_x = border_spacing.width.px();
            let spacing_y = border_spacing.height.px();
            let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
            style.padding = taffy::Rect {
                left: style_helpers::length(padding.left + spacing_x),
                right: style_helpers::length(padding.right + spacing_x),
                top: style_helpers::length(padding.top + spacing_y),
                bottom: style_helpers::length(padding.bottom + spacing_y),
            };
            taffy::Size {
                width: style_helpers::length(spacing_x),
                height: style_helpers::length(spacing_y),
            }
        }
        BorderCollapse::Collapse => first_cell_border
            .as_ref()
            .map(|border| {
                let x = side_width(border.border_left_width.0, border.border_left_style).max(
                    side_width(border.border_right_width.0, border.border_right_style),
                );
                let y = side_width(border.border_top_width.0, border.border_top_style).max(
                    side_width(border.border_bottom_width.0, border.border_bottom_style),
                );
                taffy::Size {
                    width: style_helpers::length(x),
                    height: style_helpers::length(y),
                }
            })
            .unwrap_or(taffy::Size::ZERO.map(style_helpers::length)),
    };

    if border_collapse == BorderCollapse::Collapse {
        style.border = taffy::Rect {
            left: style.gap.width,
            right: style.gap.width,
            top: style.gap.height,
            bottom: style.gap.height,
        };
    }

    let layout_children = cells
        .iter()
        .flat_map(|cell| {
            if cell.anon_children.is_empty() {
                std::slice::from_ref(&cell.node_id)
            } else {
                cell.anon_children.as_slice()
            }
        })
        .copied()
        .chain(oof_children.iter().map(|(node_id, _)| *node_id))
        .collect();
    let root_node = &mut doc.nodes[table_root_node_id];
    root_node.children = children;

    (
        TableContext {
            style,
            cells,
            oof_children,
            rows,
            columns,
            computed_grid_info: AtomicRefCell::new(None),
            border_collapse,
            border_style: first_cell_border,
            top_caption_count,
            calc_values,
        },
        layout_children,
    )
}

/// Collect `<col>` elements (and `display: table-column` elements) along with their
/// widths, which take precedence over cell widths in the fixed table layout algorithm.
/// Columns without a specified width are recorded as `auto`.
fn collect_columns(
    doc: &mut BaseDocument,
    node_id: NodeId,
    wm: WritingMode,
    columns: &mut Vec<TableColumn>,
    column_sizes: &mut Vec<TrackSizingFunction>,
) {
    let node = &doc.nodes[node_id];
    if !node.is_element() {
        return;
    }
    let Some(display) = node.display_style() else {
        return;
    };

    match display.inside() {
        DisplayInside::TableColumnGroup => {
            let first_column = columns.len();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_columns(doc, child_id, wm, columns, column_sizes);
            }
            doc.nodes[node_id].children = children;
            for column in &mut columns[first_column..] {
                column.group.get_or_insert(node_id);
            }
        }
        DisplayInside::TableColumn => {
            let style = table_taffy_style(&node.primary_styles().unwrap(), wm);
            let span: u16 = node
                .attr(local_name!("span"))
                .and_then(|val| val.parse::<u16>().ok())
                .map(|v| v.max(1))
                .unwrap_or(1);
            let column: TrackSizingFunction = match style.size.width.tag() {
                taffy::CompactLength::LENGTH_TAG => {
                    // A definite `max-width` clamps the column width; a zero width is treated as auto
                    let mut width = style.size.width.value();
                    if style.max_size.width.into_raw().tag() == taffy::CompactLength::LENGTH_TAG {
                        width = width.min(style.max_size.width.into_raw().value());
                    }
                    if width > 0.0 {
                        style_helpers::length(width)
                    } else {
                        style_helpers::auto()
                    }
                }
                taffy::CompactLength::PERCENT_TAG => {
                    style_helpers::percent(style.size.width.value())
                }
                // Browsers treat calc() widths on columns as auto
                _ => style_helpers::auto(),
            };
            // A definite `min-width` on a column acts as a floor on its width
            let column = match style.min_size.width.into_raw().tag() {
                taffy::CompactLength::LENGTH_TAG if column.max.is_auto() => style_helpers::minmax(
                    style_helpers::length(style.min_size.width.into_raw().value()),
                    style_helpers::auto(),
                ),
                _ => column,
            };
            for _ in 0..span {
                columns.push(TableColumn {
                    node_id,
                    group: None,
                });
                column_sizes.push(column);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_table_cells(
    doc: &mut BaseDocument,
    node_id: NodeId,
    wm: WritingMode,
    is_fixed: bool,
    border_collapse: BorderCollapse,
    parent: TableContainerKind,
    run: &mut AnonymousRunState,
    row: &mut u16,
    cursor: &mut ColumnCursor,
    cells: &mut Vec<TableCell>,
    captions: &mut Vec<TableCaption>,
    oof_children: &mut Vec<(NodeId, taffy::Position)>,
    rows: &mut Vec<TableRow>,
    columns: &mut Vec<TrackSizingFunction>,
    first_cell_border: &mut Option<ServoArc<Border>>,
    percent_columns: &mut Vec<(u16, f32, f32)>,
) {
    let node = &mut doc.nodes[node_id];

    if !node.is_element() {
        return;
    }

    let Some(display) = node.display_style() else {
        #[cfg(feature = "tracing")]
        tracing::info!("Ignoring table descendent because it has no styles");
        return;
    };

    if display.outside() == DisplayOutside::None {
        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
        doc.clear_subtree_layout_state(node_id);
        return;
    }

    // Absolutely positioned boxes are out-of-flow: they are laid out by their containing
    // block rather than as part of the table grid.
    let position = node.primary_styles().unwrap().clone_position();
    if position.is_absolutely_positioned() {
        oof_children.push((node_id, stylo_taffy::convert::position(position)));
        return;
    }

    if display.outside() == DisplayOutside::TableCaption {
        // Keep construct damage intact so `resolve_layout_children` builds the
        // caption's own subtree (e.g. inline text runs inside `<caption>`).
        run.close();
        let stylo_style = node.primary_styles().unwrap();
        let mut style = table_taffy_style(&stylo_style, wm);
        let caption_side = *stylo_style.get_caption_side();
        // A caption box spans the full width of the table grid and preserves its margins.
        style.grid_column = taffy::Line {
            start: style_helpers::line(1),
            end: style_helpers::line(-1),
        };
        captions.push(TableCaption {
            node_id,
            style,
            caption_side,
        });
        return;
    }

    match display.inside() {
        DisplayInside::TableRowGroup
        | DisplayInside::TableHeaderGroup
        | DisplayInside::TableFooterGroup => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            doc.clear_node_layout_state(node_id);
            run.close();
            let first_row = rows.len();
            let mut group_run = AnonymousRunState::default();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    TableContainerKind::RowGroup,
                    &mut group_run,
                    row,
                    cursor,
                    cells,
                    captions,
                    oof_children,
                    rows,
                    columns,
                    first_cell_border,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
            for row in &mut rows[first_row..] {
                row.group.get_or_insert(node_id);
            }
        }
        DisplayInside::Contents => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            doc.clear_node_layout_state(node_id);
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    parent,
                    run,
                    row,
                    cursor,
                    cells,
                    captions,
                    oof_children,
                    rows,
                    columns,
                    first_cell_border,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableRow => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            run.close();
            *row += 1;
            cursor.start_row();

            let height = node.primary_styles().and_then(|style| {
                let height = stylo_taffy::convert::dimension(style.get_height());
                (height.tag() == taffy::CompactLength::LENGTH_TAG).then(|| height.value())
            });
            rows.push(TableRow {
                node_id,
                group: None,
                height,
                is_constrained: height.is_some(),
            });

            doc.clear_node_layout_state(node_id);
            let mut row_run = AnonymousRunState::default();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    TableContainerKind::Row,
                    &mut row_run,
                    row,
                    cursor,
                    cells,
                    captions,
                    oof_children,
                    rows,
                    columns,
                    first_cell_border,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableCell => {
            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            run.close_cell();
            if parent != TableContainerKind::Row && !run.open_anon_row {
                run.open_anon_row = true;
                start_anonymous_row(row, cursor, rows);
            }
            let stylo_style = &node.primary_styles().unwrap();
            let colspan: u16 = node
                .attr(local_name!("colspan"))
                .and_then(|val| val.parse().ok())
                .unwrap_or(1);
            let rowspan: u16 = node
                .attr(local_name!("rowspan"))
                .and_then(|val| val.parse::<u16>().ok())
                .map(|v| v.clamp(1, 65534))
                .unwrap_or(1);
            let mut style = table_taffy_style(stylo_style, wm);
            let col = cursor.next_free();

            // In the collapsed borders model the borders are laid out as gutters between
            // the cells (see the table's `gap`) rather than as part of the cells
            if border_collapse == BorderCollapse::Collapse {
                style.border = taffy::Rect::ZERO.map(style_helpers::length);
            }

            if first_cell_border.is_none() {
                *first_cell_border = Some(stylo_style.clone_border());
            }

            // In the fixed table layout algorithm the widths of columns are not
            // affected by cell contents, so cells must not impose a min-content
            // floor on their tracks.
            if is_fixed {
                style.min_size.width = style_helpers::length(0.0);
            }

            // Column widths from `<col>` elements take precedence over cell widths
            let col_needs_width =
                (col as usize) >= columns.len() || columns[col as usize].max.is_auto();
            if *row == 1 && col_needs_width {
                let column: TrackSizingFunction = match style.size.width.tag() {
                    taffy::CompactLength::LENGTH_TAG => {
                        let len = style.size.width.value();
                        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
                        let border = style.border.resolve_or_zero(None, resolve_calc_value);
                        match style.box_sizing {
                            taffy::BoxSizing::ContentBox => style_helpers::length(
                                len + padding.left + padding.right + border.left + border.right,
                            ),
                            taffy::BoxSizing::BorderBox => style_helpers::length(len),
                        }
                    }
                    taffy::CompactLength::PERCENT_TAG => {
                        if is_fixed {
                            let extra = match style.box_sizing {
                                taffy::BoxSizing::ContentBox => {
                                    let padding =
                                        style.padding.resolve_or_zero(None, resolve_calc_value);
                                    let border =
                                        style.border.resolve_or_zero(None, resolve_calc_value);
                                    padding.left + padding.right + border.left + border.right
                                }
                                taffy::BoxSizing::BorderBox => 0.0,
                            };
                            // Resolved in `build_table_context` once the column count is known
                            percent_columns.push((col, style.size.width.value(), extra));
                            style_helpers::percent(style.size.width.value())
                        } else {
                            style_helpers::auto()
                        }
                    }
                    taffy::CompactLength::AUTO_TAG => style_helpers::auto(),
                    // Dimension values are always length, percentage, auto or calc(),
                    // so any other tag is a calc() value. Pass it through so that
                    // Taffy resolves it against the table's inner width.
                    _ => style.size.width.into(),
                };
                if (col as usize) < columns.len() {
                    if !column.max.is_auto() {
                        columns[col as usize] = column;
                    }
                } else {
                    columns.resize(col as usize, style_helpers::auto());
                    columns.push(column);
                }
            }

            // The margin properties do not apply to table-internal elements
            style.margin = taffy::Rect::ZERO.map(style_helpers::length);

            // Let Taffy auto-place the column. Combined with
            // `grid_auto_flow: RowDense` set on the table root, each cell
            // scans from the first track in its row for a free position,
            // which makes cells automatically skip columns occupied by
            // rowspan cells from earlier rows.
            style.grid_column = taffy::Line {
                start: style_helpers::auto(),
                end: style_helpers::span(colspan),
            };
            style.grid_row = taffy::Line {
                start: style_helpers::line(*row as i16),
                end: style_helpers::span(rowspan),
            };
            if rowspan == 1 && style.size.height.tag() == taffy::CompactLength::LENGTH_TAG {
                if let Some(row) = rows.last_mut() {
                    row.is_constrained = true;
                }
            }

            style.size.width = style_helpers::auto();
            cells.push(TableCell {
                node_id,
                anon_children: Vec::new(),
                span_full_row: false,
                row: row.saturating_sub(1),
                column: col,
                style,
            });

            cursor.place(colspan, rowspan);
        }
        DisplayInside::Flow
        | DisplayInside::FlowRoot
        | DisplayInside::Flex
        | DisplayInside::Grid
        | DisplayInside::GridLanes
        | DisplayInside::Ruby
        | DisplayInside::RubyBase
        | DisplayInside::RubyBaseContainer
        | DisplayInside::RubyText
        | DisplayInside::RubyTextContainer
        | DisplayInside::WebkitBox
        | DisplayInside::Table => {
            // CSS 2.1 §17.2.1: wrap a contiguous run of non-table-internal siblings in a
            // single anonymous table-cell (and an anonymous table-row when not already
            // inside a row). Keep construct damage intact so `resolve_layout_children`
            // builds each wrapped child's own subtree.
            if let Some(cell_idx) = run.open_anon_cell {
                cells[cell_idx].anon_children.push(node_id);
            } else {
                let span_full_row = if parent != TableContainerKind::Row && !run.open_anon_row {
                    run.open_anon_row = true;
                    start_anonymous_row(row, cursor, rows)
                } else {
                    false
                };
                let col = cursor.next_free();
                let style = taffy::Style {
                    display: taffy::Display::Block,
                    min_size: taffy::Size {
                        width: if is_fixed {
                            style_helpers::length(0.0)
                        } else {
                            style_helpers::auto()
                        },
                        height: style_helpers::auto(),
                    },
                    grid_column: taffy::Line {
                        start: style_helpers::auto(),
                        end: style_helpers::span(1),
                    },
                    grid_row: taffy::Line {
                        start: style_helpers::line(*row as i16),
                        end: style_helpers::span(1),
                    },
                    ..taffy::Style::DEFAULT
                };
                let cell_idx = cells.len();
                cells.push(TableCell {
                    node_id,
                    anon_children: vec![node_id],
                    span_full_row,
                    row: row.saturating_sub(1),
                    column: col,
                    style,
                });
                cursor.place(1, 1);
                run.open_anon_cell = Some(cell_idx);
            }
        }
        DisplayInside::TableColumnGroup | DisplayInside::TableColumn => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            doc.clear_subtree_layout_state(node_id);
            run.close();
        }
        DisplayInside::Math => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Ignore unsupported MathML layout.
        }
        DisplayInside::None => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            doc.clear_subtree_layout_state(node_id);
            // Ignore
        }
    }
}

pub struct RangeIter(range::RangeIter<usize>);

impl Iterator for RangeIter {
    type Item = taffy::NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(taffy::NodeId::from)
    }
}

impl taffy::TraversePartialTree for TableTreeWrapper<'_, '_> {
    type ChildIter<'a>
        = RangeIter
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, _node_id: taffy::NodeId) -> Self::ChildIter<'_> {
        RangeIter(range::Range::from(0..self.ctx.cells.len()).into_iter())
    }

    #[inline(always)]
    fn child_count(&self, _node_id: taffy::NodeId) -> usize {
        self.ctx.cells.len()
    }

    #[inline(always)]
    fn get_child_id(&self, _node_id: taffy::NodeId, index: usize) -> taffy::NodeId {
        index.into()
    }
}
impl taffy::TraverseTree for TableTreeWrapper<'_, '_> {}

impl taffy::LayoutPartialTree for TableTreeWrapper<'_, '_> {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, _node_id: taffy::NodeId) -> &taffy::Style<Atom> {
        &self.ctx.style
    }

    fn resolve_calc_value(&self, calc: CalcHandle, parent_size: f32) -> f32 {
        resolve_calc_value(calc, parent_size)
    }

    fn set_unrounded_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        let cell = &self.ctx.cells[usize::from(node_id)];
        if cell.anon_children.is_empty() {
            let node_id = crate::taffy_node_id(cell.node_id);
            self.doc.set_unrounded_layout(node_id, layout);
        } else {
            for &child_id in &cell.anon_children {
                let child_layout = self.doc.nodes[child_id].unrounded_layout_mut();
                child_layout.location.x += layout.location.x;
                child_layout.location.y += layout.location.y;
            }
        }
    }

    fn compute_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        let cell = &self.ctx.cells[usize::from(node_id)];
        if cell.anon_children.is_empty() {
            let node_id = crate::taffy_node_id(cell.node_id);
            self.doc.compute_child_layout(node_id, inputs)
        } else {
            let mut wrapper = TableAnonCellWrapper {
                doc: &mut *self.doc,
                children: &cell.anon_children,
                style: &cell.style,
            };
            taffy::compute_block_layout(&mut wrapper, node_id, inputs, None)
        }
    }
}

/// Virtual block formatting context for an anonymous `table-cell` generated per
/// CSS 2.1 §17.2.1 around a contiguous run of non-table-internal children.
struct TableAnonCellWrapper<'a, 'doc> {
    doc: &'a mut LayoutPassState<'doc>,
    children: &'a [NodeId],
    style: &'a taffy::Style<Atom>,
}

impl taffy::TraversePartialTree for TableAnonCellWrapper<'_, '_> {
    type ChildIter<'a>
        = RangeIter
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, _node_id: taffy::NodeId) -> Self::ChildIter<'_> {
        RangeIter(range::Range::from(0..self.children.len()).into_iter())
    }

    #[inline(always)]
    fn child_count(&self, _node_id: taffy::NodeId) -> usize {
        self.children.len()
    }

    #[inline(always)]
    fn get_child_id(&self, _node_id: taffy::NodeId, index: usize) -> taffy::NodeId {
        index.into()
    }
}
impl taffy::TraverseTree for TableAnonCellWrapper<'_, '_> {}

impl taffy::LayoutPartialTree for TableAnonCellWrapper<'_, '_> {
    type CoreContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, _node_id: taffy::NodeId) -> Self::CoreContainerStyle<'_> {
        self.style
    }

    fn resolve_calc_value(&self, calc: CalcHandle, parent_size: f32) -> f32 {
        resolve_calc_value(calc, parent_size)
    }

    fn set_unrounded_layout(&mut self, node_id: taffy::NodeId, layout: &taffy::Layout) {
        let child_id = crate::taffy_node_id(self.children[usize::from(node_id)]);
        self.doc.set_unrounded_layout(child_id, layout)
    }

    fn compute_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: taffy::tree::LayoutInput,
    ) -> taffy::LayoutOutput {
        let child_id = crate::taffy_node_id(self.children[usize::from(node_id)]);
        self.doc.compute_child_layout(child_id, inputs)
    }
}

impl taffy::LayoutBlockContainer for TableAnonCellWrapper<'_, '_> {
    type BlockContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type BlockItemStyle<'a>
        = stylo_taffy::TaffyStyloStyle<crate::node::ComputedStyleRef<'a>>
    where
        Self: 'a;

    fn get_block_container_style(&self, _node_id: taffy::NodeId) -> Self::BlockContainerStyle<'_> {
        self.style
    }

    fn get_block_child_style(&self, child_node_id: taffy::NodeId) -> Self::BlockItemStyle<'_> {
        let child_id = self.children[usize::from(child_node_id)];
        self.doc.child_layout_style(&self.doc.nodes[child_id])
    }

    fn compute_block_child_layout(
        &mut self,
        node_id: taffy::NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut taffy::BlockContext<'_>>,
    ) -> taffy::LayoutOutput {
        let child_id = crate::taffy_node_id(self.children[usize::from(node_id)]);
        self.doc
            .compute_block_child_layout(child_id, inputs, block_ctx)
    }
}

impl taffy::LayoutGridContainer for TableTreeWrapper<'_, '_> {
    type GridContainerStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a taffy::Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: taffy::NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: taffy::NodeId) -> Self::GridItemStyle<'_> {
        &self.ctx.cells[usize::from(child_node_id)].style
    }

    fn set_detailed_grid_info(
        &mut self,
        _node_id: taffy::NodeId,
        detailed_grid_info: DetailedGridInfo<Atom>,
    ) {
        *self.ctx.computed_grid_info.borrow_mut() = Some(detailed_grid_info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::SpecialElementData;
    use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};
    use blitz_traits::shell::{ColorScheme, Viewport};

    fn make_test_doc() -> (BaseDocument, NodeId) {
        let mut doc = BaseDocument::new(DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            ..Default::default()
        });
        let root_id = doc.root_node().id;
        let mut mutator = doc.mutate();
        let html = mutator.create_element(qual_name!("html", html), vec![]);
        let body = mutator.create_element(
            qual_name!("body", html),
            vec![Attribute {
                name: qual_name!("style"),
                value: "margin: 0; width: 800px; height: 600px;".to_string(),
            }],
        );
        mutator.append_children(html, &[body]);
        mutator.append_children(root_id, &[html]);
        drop(mutator);
        (doc, body)
    }

    fn style_attr(style: &str) -> Attribute {
        Attribute {
            name: qual_name!("style"),
            value: style.to_string(),
        }
    }

    #[test]
    fn table_block_thead_and_tbody_stack_vertically() {
        let (mut doc, body) = make_test_doc();
        let (table, thead, tr_head, tbody, tr_body) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr("display: table; width: 280px;")],
            );
            let thead = mutator.create_element(
                qual_name!("thead", html),
                vec![style_attr("display: block; height: 32px;")],
            );
            let tr_head = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: flex; height: 32px;")],
            );
            let tbody = mutator.create_element(
                qual_name!("tbody", html),
                vec![style_attr("display: block; height: 180px;")],
            );
            let tr_body = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: flex; height: 36px;")],
            );
            mutator.append_children(thead, &[tr_head]);
            mutator.append_children(tbody, &[tr_body]);
            mutator.append_children(table, &[thead, tbody]);
            mutator.append_children(body, &[table]);
            (table, thead, tr_head, tbody, tr_body)
        };

        doc.resolve_at_frame_time();

        let thead_layout = *doc.nodes[thead].final_layout();
        let tbody_layout = *doc.nodes[tbody].final_layout();
        let tr_head_layout = *doc.nodes[tr_head].final_layout();
        let tr_body_layout = *doc.nodes[tr_body].final_layout();

        assert!(
            thead_layout.size.width >= 270.0,
            "thead width should span table, got {:?}",
            thead_layout
        );
        assert_eq!(thead_layout.size.height, 32.0);
        assert!(
            tbody_layout.size.width >= 270.0,
            "tbody width should span table, got {:?}",
            tbody_layout
        );
        assert_eq!(tbody_layout.size.height, 180.0);
        assert!(
            tbody_layout.location.y >= thead_layout.location.y + 32.0,
            "tbody should stack below thead: thead={:?}, tbody={:?}",
            thead_layout,
            tbody_layout
        );
        assert_eq!(
            tbody_layout.location.x, thead_layout.location.x,
            "thead and tbody must stack vertically, not side-by-side"
        );
        assert!(tr_head_layout.size.width >= 270.0 && tr_head_layout.size.height == 32.0);
        assert!(tr_body_layout.size.width >= 270.0 && tr_body_layout.size.height == 36.0);

        let SpecialElementData::TableRoot(ctx) = &doc.nodes[table]
            .data
            .downcast_element()
            .unwrap()
            .special_data
        else {
            panic!("table must have TableRoot special data");
        };
        assert_eq!(
            ctx.cells.len(),
            1,
            "contiguous non-table children share one anonymous table-cell"
        );
    }

    #[test]
    fn table_row_wraps_contiguous_non_cell_children_in_single_column() {
        let (mut doc, body) = make_test_doc();
        let (table, td1, div1, div2, td2) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr(
                    "display: table; width: 300px; border-collapse: collapse;",
                )],
            );
            let tr = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td1 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr(
                    "display: table-cell; width: 100px; height: 20px;",
                )],
            );
            let div1 = mutator.create_element(
                qual_name!("div", html),
                vec![style_attr("display: block; width: 80px; height: 20px;")],
            );
            let div2 = mutator.create_element(
                qual_name!("div", html),
                vec![style_attr("display: block; width: 80px; height: 30px;")],
            );
            let td2 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr(
                    "display: table-cell; width: 100px; height: 20px;",
                )],
            );
            mutator.append_children(tr, &[td1, div1, div2, td2]);
            mutator.append_children(table, &[tr]);
            mutator.append_children(body, &[table]);
            (table, td1, div1, div2, td2)
        };

        doc.resolve_at_frame_time();

        let td1_layout = *doc.nodes[td1].final_layout();
        let div1_layout = *doc.nodes[div1].final_layout();
        let div2_layout = *doc.nodes[div2].final_layout();
        let td2_layout = *doc.nodes[td2].final_layout();

        assert_eq!(div1_layout.location.x, div2_layout.location.x);
        assert!(div2_layout.location.y >= div1_layout.location.y + 20.0);
        assert!(div1_layout.location.x >= td1_layout.location.x + td1_layout.size.width);
        assert!(td2_layout.location.x >= div1_layout.location.x + div1_layout.size.width);

        let SpecialElementData::TableRoot(ctx) = &doc.nodes[table]
            .data
            .downcast_element()
            .unwrap()
            .special_data
        else {
            panic!("table must have TableRoot special data");
        };
        assert_eq!(
            ctx.cells.len(),
            3,
            "tr should have 3 cells (td1, anon[div1, div2], td2)"
        );
    }

    #[test]
    fn table_row_group_with_flex_rows_stacks_vertically() {
        let (mut doc, body) = make_test_doc();
        let (tr1, td1, tr2, td2) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr(
                    "display: table; width: 280px; border-collapse: collapse;",
                )],
            );
            let tbody = mutator.create_element(
                qual_name!("tbody", html),
                vec![style_attr("display: table-row-group;")],
            );
            let tr1 = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: flex; height: 32px;")],
            );
            let td1 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr(
                    "display: block; padding: 0; width: 40px; height: 32px;",
                )],
            );
            let tr2 = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: flex; height: 36px; margin-top: 8px;")],
            );
            let td2 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr(
                    "display: block; padding: 0; width: 40px; height: 36px;",
                )],
            );
            mutator.append_children(tr1, &[td1]);
            mutator.append_children(tr2, &[td2]);
            mutator.append_children(tbody, &[tr1, tr2]);
            mutator.append_children(table, &[tbody]);
            mutator.append_children(body, &[table]);
            (tr1, td1, tr2, td2)
        };

        doc.resolve_at_frame_time();

        let tr1_layout = *doc.nodes[tr1].final_layout();
        let td1_layout = *doc.nodes[td1].final_layout();
        let tr2_layout = *doc.nodes[tr2].final_layout();
        let td2_layout = *doc.nodes[td2].final_layout();

        assert_eq!(tr1_layout.size.width, 280.0);
        assert_eq!(tr1_layout.size.height, 32.0);
        assert_eq!(tr2_layout.size.width, 280.0);
        assert_eq!(tr2_layout.size.height, 36.0);
        assert!(
            tr2_layout.location.y >= tr1_layout.location.y + 40.0,
            "margin-top should be preserved between flex rows: tr1={:?}, tr2={:?}",
            tr1_layout,
            tr2_layout
        );
        assert_eq!(td1_layout.size.width, 40.0);
        assert_eq!(td1_layout.size.height, 32.0);
        assert_eq!(td2_layout.size.width, 40.0);
        assert_eq!(td2_layout.size.height, 36.0);
    }

    #[test]
    fn table_caption_top_lays_out_above_rows() {
        let (mut doc, body) = make_test_doc();
        let (table, caption, td_head, td_body) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr(
                    "display: table; width: 300px; border-collapse: collapse;",
                )],
            );
            let caption = mutator.create_element(
                qual_name!("caption", html),
                vec![style_attr(
                    "display: table-caption; height: 24px; margin-bottom: 10px;",
                )],
            );
            let thead = mutator.create_element(
                qual_name!("thead", html),
                vec![style_attr("display: table-header-group;")],
            );
            let tr_head = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td_head = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 30px;")],
            );
            let td_head2 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 30px;")],
            );
            let tbody = mutator.create_element(
                qual_name!("tbody", html),
                vec![style_attr("display: table-row-group;")],
            );
            let tr_body = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td_body = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 40px;")],
            );
            let td_body2 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 40px;")],
            );
            mutator.append_children(tr_head, &[td_head, td_head2]);
            mutator.append_children(thead, &[tr_head]);
            mutator.append_children(tr_body, &[td_body, td_body2]);
            mutator.append_children(tbody, &[tr_body]);
            mutator.append_children(table, &[caption, thead, tbody]);
            mutator.append_children(body, &[table]);
            (table, caption, td_head, td_body)
        };

        doc.resolve_at_frame_time();

        let layout_children = doc.nodes[table].layout_children.borrow();
        let list = layout_children
            .as_deref()
            .expect("table layout_children must be present");
        assert!(
            list.contains(&caption),
            "table-caption must be included in table layout_children"
        );

        let SpecialElementData::TableRoot(ctx) = &doc.nodes[table]
            .data
            .downcast_element()
            .unwrap()
            .special_data
        else {
            panic!("table must have TableRoot special data");
        };
        assert_eq!(ctx.top_caption_count, 1);

        let caption_layout = *doc.nodes[caption].final_layout();
        let td_head_layout = *doc.nodes[td_head].final_layout();
        let td_body_layout = *doc.nodes[td_body].final_layout();

        assert!(
            caption_layout.size.width >= 290.0,
            "top caption should span all table columns, got {:?}",
            caption_layout
        );
        assert_eq!(caption_layout.size.height, 24.0);
        assert!(
            caption_layout.location.y + caption_layout.size.height <= td_head_layout.location.y,
            "top caption must lay out above header row: caption={:?}, td_head={:?}",
            caption_layout,
            td_head_layout
        );
        assert!(
            td_head_layout.location.y
                >= caption_layout.location.y + caption_layout.size.height + 10.0,
            "top caption margin-bottom should be preserved: caption={:?}, td_head={:?}",
            caption_layout,
            td_head_layout
        );
        assert!(
            td_body_layout.location.y >= td_head_layout.location.y + td_head_layout.size.height,
            "body row should lay out below header row: td_head={:?}, td_body={:?}",
            td_head_layout,
            td_body_layout
        );
    }

    #[test]
    fn table_caption_bottom_lays_out_below_last_row() {
        let (mut doc, body) = make_test_doc();
        let (table, caption, td_head, td_row1, td_row2) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr(
                    "display: table; width: 300px; border-collapse: collapse;",
                )],
            );
            // HTML5 places <caption> first in DOM even when styled with `caption-side: bottom`.
            let caption = mutator.create_element(
                qual_name!("caption", html),
                vec![style_attr(
                    "display: table-caption; caption-side: bottom; height: 24px; margin-top: 16px;",
                )],
            );
            let thead = mutator.create_element(
                qual_name!("thead", html),
                vec![style_attr("display: table-header-group;")],
            );
            let tr_head = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td_head = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 30px;")],
            );
            let td_head2 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 30px;")],
            );
            let tbody = mutator.create_element(
                qual_name!("tbody", html),
                vec![style_attr("display: table-row-group;")],
            );
            let tr1 = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td_row1 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 40px;")],
            );
            let td_row1b = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 40px;")],
            );
            let tr2 = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td_row2 = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 40px;")],
            );
            let td_row2b = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 40px;")],
            );
            mutator.append_children(tr_head, &[td_head, td_head2]);
            mutator.append_children(thead, &[tr_head]);
            mutator.append_children(tr1, &[td_row1, td_row1b]);
            mutator.append_children(tr2, &[td_row2, td_row2b]);
            mutator.append_children(tbody, &[tr1, tr2]);
            mutator.append_children(table, &[caption, thead, tbody]);
            mutator.append_children(body, &[table]);
            (table, caption, td_head, td_row1, td_row2)
        };

        doc.resolve_at_frame_time();

        let layout_children = doc.nodes[table].layout_children.borrow();
        let list = layout_children
            .as_deref()
            .expect("table layout_children must be present");
        assert!(
            list.contains(&caption),
            "bottom table-caption must be included in table layout_children"
        );

        let SpecialElementData::TableRoot(ctx) = &doc.nodes[table]
            .data
            .downcast_element()
            .unwrap()
            .special_data
        else {
            panic!("table must have TableRoot special data");
        };
        assert_eq!(ctx.top_caption_count, 0);

        let caption_layout = *doc.nodes[caption].final_layout();
        let td_head_layout = *doc.nodes[td_head].final_layout();
        let td_row1_layout = *doc.nodes[td_row1].final_layout();
        let td_row2_layout = *doc.nodes[td_row2].final_layout();

        assert!(
            caption_layout.size.width >= 290.0,
            "bottom caption should span all table columns, got {:?}",
            caption_layout
        );
        assert_eq!(caption_layout.size.height, 24.0);
        assert!(
            td_row1_layout.location.y >= td_head_layout.location.y + td_head_layout.size.height
        );
        assert!(
            td_row2_layout.location.y >= td_row1_layout.location.y + td_row1_layout.size.height
        );
        assert!(
            caption_layout.location.y >= td_row2_layout.location.y + td_row2_layout.size.height,
            "bottom caption must lay out below last row: td_row2={:?}, caption={:?}",
            td_row2_layout,
            caption_layout
        );
        assert!(
            caption_layout.location.y
                >= td_row2_layout.location.y + td_row2_layout.size.height + 16.0,
            "bottom caption margin-top should be preserved: td_row2={:?}, caption={:?}",
            td_row2_layout,
            caption_layout
        );
    }

    #[test]
    fn table_caption_with_text_and_anonymous_block_children() {
        let (mut doc, body) = make_test_doc();
        let (table, caption, thead, tbody) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr("display: table; width: 280px;")],
            );
            let caption = mutator.create_element(
                qual_name!("caption", html),
                vec![style_attr(
                    "display: table-caption; caption-side: bottom; margin-top: 12px;",
                )],
            );
            let caption_text = mutator.create_text_node("A list of your recent invoices.");
            let thead = mutator.create_element(
                qual_name!("thead", html),
                vec![style_attr("display: block; height: 32px;")],
            );
            let tbody = mutator.create_element(
                qual_name!("tbody", html),
                vec![style_attr("display: block; height: 180px;")],
            );
            mutator.append_children(caption, &[caption_text]);
            mutator.append_children(table, &[caption, thead, tbody]);
            mutator.append_children(body, &[table]);
            (table, caption, thead, tbody)
        };

        doc.resolve_at_frame_time();

        let layout_children = doc.nodes[table].layout_children.borrow();
        let list = layout_children
            .as_deref()
            .expect("table layout_children must be present");
        assert!(list.contains(&caption));
        assert!(list.contains(&thead));
        assert!(list.contains(&tbody));

        let caption_layout = *doc.nodes[caption].final_layout();
        let thead_layout = *doc.nodes[thead].final_layout();
        let tbody_layout = *doc.nodes[tbody].final_layout();

        assert!(
            caption_layout.size.width >= 270.0 && caption_layout.size.height > 0.0,
            "text caption should have non-zero width and height, got {:?}",
            caption_layout
        );
        assert!(
            tbody_layout.location.y >= thead_layout.location.y + thead_layout.size.height,
            "anonymous block children should still stack vertically: thead={:?}, tbody={:?}",
            thead_layout,
            tbody_layout
        );
        assert!(
            caption_layout.location.y >= tbody_layout.location.y + tbody_layout.size.height + 12.0,
            "bottom caption should lay out below anonymous block children with margin preserved: tbody={:?}, caption={:?}",
            tbody_layout,
            caption_layout
        );
    }

    #[test]
    fn table_caption_inherits_caption_side_bottom_from_table() {
        let (mut doc, body) = make_test_doc();
        let (table, caption, td) = {
            let mut mutator = doc.mutate();
            let table = mutator.create_element(
                qual_name!("table", html),
                vec![style_attr(
                    "display: table; width: 300px; border-collapse: collapse; caption-side: bottom;",
                )],
            );
            let caption = mutator.create_element(
                qual_name!("caption", html),
                vec![style_attr("display: table-caption; height: 20px;")],
            );
            let tbody = mutator.create_element(
                qual_name!("tbody", html),
                vec![style_attr("display: table-row-group;")],
            );
            let tr = mutator.create_element(
                qual_name!("tr", html),
                vec![style_attr("display: table-row;")],
            );
            let td = mutator.create_element(
                qual_name!("td", html),
                vec![style_attr("display: table-cell; height: 30px;")],
            );
            mutator.append_children(tr, &[td]);
            mutator.append_children(tbody, &[tr]);
            mutator.append_children(table, &[caption, tbody]);
            mutator.append_children(body, &[table]);
            (table, caption, td)
        };

        doc.resolve_at_frame_time();

        let SpecialElementData::TableRoot(ctx) = &doc.nodes[table]
            .data
            .downcast_element()
            .unwrap()
            .special_data
        else {
            panic!("table must have TableRoot special data");
        };
        assert_eq!(ctx.top_caption_count, 0);

        let caption_layout = *doc.nodes[caption].final_layout();
        let td_layout = *doc.nodes[td].final_layout();

        assert!(caption_layout.size.width >= 290.0);
        assert_eq!(caption_layout.size.height, 20.0);
        assert!(
            caption_layout.location.y >= td_layout.location.y + td_layout.size.height,
            "inherited caption-side: bottom should place caption below row: td={:?}, caption={:?}",
            td_layout,
            caption_layout
        );
    }
}
