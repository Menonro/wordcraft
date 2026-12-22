//! Table layout: column widths, cell boxes, row heights, merged cells, borders and shading,
//! table-style conditional formatting. Rows are laid out as free-standing boxes; pagination
//! moves whole rows or splits them between lines (`split_row`).

use wordcraft_doc::numbering::Counters;
use wordcraft_doc::props::{Align, Border, Borders, HeightRule, Rgb, TextDirection, VAlign, VMerge};
use wordcraft_doc::styles::{PartSet, TablePart, TableStyleProps};
use wordcraft_doc::{Block, Blocks, Paragraph, Row, StoryRef, Table};
use wordcraft_geom::Rect;

use crate::boxes::{Around, BoxContext};
use crate::para::{CellText, ClKind, Line, ParaLayout};
use crate::{BoxInput, BoxLayout, Ctx, Placed, ViewMode, layout_box};

/// Largest preferred table width, as a share of the text column, that a file can ask for.
const MAX_WIDTH_SHARE: f32 = 10.0;

pub struct RowLayout {
    pub height: f32,
    /// Items relative to the table's top-left (x) and the row's top (y).
    pub items: Vec<Placed>,
    /// The room the row keeps below its text: the bottom cell margin and border band. Part of a
    /// row split across pages keeps it too.
    pub bottom: f32,
    /// The width of the border below a row that another row follows (it belongs to the next
    /// row's top band). Word wants it on the page too: the row fits only where its height and
    /// this border do.
    pub edge: f32,
    /// The least height of a part of an at-least row that goes on to another page: the row's
    /// height, its cells' margins and the bands of the borders around the part there (the
    /// table's top border and the last row's bottom border). Zero for a row without one.
    pub floor: f32,
    /// The row's cells: the items each one owns and where its content ends.
    pub cells: Vec<CellPart>,
    /// The rows of the tables in the row's cells, for where a page ends in the row (see
    /// [`InnerRow`]).
    pub inner: Vec<InnerRow>,
    /// The least height of an at-least row as Word lays it out: the height asked for with the
    /// cells' margins and border bands on top. `None` for any other row and for the parts of a
    /// split one.
    pub least: Option<f32>,
}

/// A row of a table in a cell, as the split of the row around it needs it. Where a page ends
/// under it Word closes that table there, so it stays on the page only where the border the
/// table closes with fits under it too, as under a row of a table in the text (its own
/// [`RowLayout::edge`]), and it goes on whole when it can't split.
#[derive(Clone, Debug, PartialEq)]
pub struct InnerRow {
    /// The table's path and the row's number in it, as the row's [`Placed::Cell`]s have them.
    pub table: Vec<u32>,
    pub row: usize,
    /// The room the closing border needs under it; none under the table's last row, which has
    /// that border in its own height.
    pub edge: f32,
    /// The room it keeps below its text: its own [`RowLayout::bottom`].
    pub below: f32,
    /// It never splits: marked "can't split", or of an exact height.
    pub fixed: bool,
    /// Its least height, for an at-least row: its own [`RowLayout::least`].
    pub least: Option<f32>,
}

impl InnerRow {
    /// Whether the text at `path` is in this row (in a table in one of its cells too).
    pub(crate) fn holds(&self, path: &[u32]) -> bool {
        path.get(..self.table.len()) == Some(self.table.as_slice()) && path.get(self.table.len()).is_some_and(|r| usize::try_from(*r) == Ok(self.row))
    }

    /// The cell of this row that the text at `path` is in: the table, the row and the cell's
    /// number in it.
    fn cell_of(&self, path: &[u32]) -> Option<(&[u32], usize, u32)> {
        let cell = path.get(self.table.len() + 1).filter(|_| self.holds(path))?;
        Some((self.table.as_slice(), self.row, *cell))
    }
}

/// The rows of the tables in a row's cells, by table and number.
type InnerRows<'r> = std::collections::BTreeMap<(&'r [u32], usize), &'r InnerRow>;

fn inner_rows(row: &RowLayout) -> InnerRows<'_> {
    row.inner.iter().map(|n| ((n.table.as_slice(), n.row), n)).collect()
}

/// The rows of `rows` that what is at `path` is in, from the outermost in.
fn rows_holding<'r>(rows: &InnerRows<'r>, path: &[u32]) -> Vec<&'r InnerRow> {
    let at = |d: usize| Some((path.get(..d)?, usize::try_from(*path.get(d)?).ok()?));
    (1..path.len()).filter_map(|d| rows.get(&at(d)?).copied()).collect()
}

/// A cell of a [`RowLayout`].
pub struct CellPart {
    /// Top cell margin and visible border band retained on a continuation.
    pub(crate) top: f32,
    /// Its items in the row's `items` (its fill, text, borders and cell area).
    pub items: std::ops::Range<usize>,
    /// Where its content ends below the row's top, its last paragraph's space after included
    /// (what the part of the row left on a page must hold); `None` for turned text and a cell
    /// covered by a vertical merge.
    pub end: Option<f32>,
    /// How far a cell aligned to the middle or bottom of its row moved its content down, for
    /// splitting the row; `None` for a cell at the top.
    pub(crate) align: Option<CellAlign>,
    /// Its top edge where the row starts, or goes on, at the top of a page; `None` for a cell
    /// covered by a vertical merge and in a row of an exact height.
    pub(crate) page_top: Option<PageTop>,
}

/// A cell's top edge where its row starts, or goes on, at the top of a page the table doesn't
/// start on. Word draws there the border the row would have as the table's first row, the cell's
/// own top border or else the table's, and keeps the text clear of that one; the border between
/// the row and the one above stays behind on the page before.
#[derive(Clone)]
pub(crate) struct PageTop {
    /// That border.
    pub border: Option<Border>,
    /// From where to where it runs.
    pub x: (f32, f32),
    /// How much further down than in the row its band puts the cell's content (negative: up).
    pub lift: f32,
    /// The cell's content in the row's `items`.
    pub content: std::ops::Range<usize>,
}

/// The vertical alignment applied to a cell's content (see [`CellPart::align`]).
#[derive(Clone)]
pub(crate) struct CellAlign {
    /// The cell's content in the row's `items`.
    pub content: std::ops::Range<usize>,
    pub valign: VAlign,
    /// How far the content moved down.
    pub dy: f32,
    /// The height it was aligned by: the content and the cell's margins.
    pub height: f32,
}

/// How a row of a table inside a cell opens at the top of a page, where the row around it splits
/// just above it: like an outer row ([`PageTop`]), with the border it would have as its table's
/// first row.
#[derive(Clone, Default)]
pub(crate) struct RowTop {
    /// How much further down than in the table that border's band puts the row's content.
    pub lift: f32,
    /// The room over the text of the row's own continuation: the top cell margin and that
    /// border's band.
    pub top: f32,
    /// That border, cell by cell.
    pub borders: Vec<Option<Border>>,
}

/// [`RowTop`] by the table's story and path and the row's number.
pub(crate) type RowTops = std::collections::HashMap<(StoryRef, Vec<u32>, usize), RowTop>;

pub struct TableLayout {
    /// Table x offset within the column.
    pub x: f32,
    pub width: f32,
    pub rows: Vec<RowLayout>,
}

const DEFAULT_MARGINS: [f32; 4] = [0.0, 5.4, 0.0, 5.4];

/// The longest line turned text gets when its row height isn't exact (a Letter page's body
/// height): longer text wraps.
const TURNED_MAX: f32 = 648.0;
/// The longest line turned text ever gets (Word's largest page, 22 inches).
const TURNED_LIMIT: f32 = 1584.0;

/// A cell whose text is turned, between the two passes of [`layout_table`].
struct Turned {
    turn: TextDirection,
    /// Line length it was laid out with, and how far its lines reach across the cell.
    len: f32,
    across: f32,
    /// List counters and equation count before the cell, to lay it out again the same way.
    snap: (Counters, u32),
    /// Its table style parts and cell index in the row.
    region: Region,
    ci: usize,
    /// Top margin plus top border band.
    top: f32,
}

/// Whether the last paragraph of a cell's `blocks` comes right after a table in the text flow.
/// Measured in Word for Windows: an empty one there takes no room at all, as if the cell ended
/// with the nested table (the mark ending the cell needs a paragraph to sit in, and Word gives
/// that paragraph no line). After a floating table it is laid out as any other paragraph.
fn ends_with_table(blocks: &Blocks) -> bool {
    let before_last = blocks.len().checked_sub(2).and_then(|i| blocks.get(i));
    matches!(before_last.map(|b| &**b), Some(Block::Table(t)) if t.props.float.is_none())
}

/// The number of grid columns of `t` ([`Table::cols`]), which walks every row (each row counted
/// as a step of [`crate::work`]).
fn grid_cols(t: &Table) -> usize {
    crate::work::steps(t.rows.len());
    t.cols()
}

/// How long the lines laid out in `items` are without the room they didn't use: the length
/// turned text needs so that nothing wraps.
fn natural_length(items: &[Placed]) -> f32 {
    let mut len = 0.0f32;
    for it in items {
        let Placed::Lines { para, l0, l1, x, .. } = it else { continue };
        let indents = para.rp.indent_left.max(0.0) + para.rp.indent_right.max(0.0) + para.rp.indent_first.max(0.0);
        for l in para.lines.get(*l0..*l1).unwrap_or(&[]) {
            let (mut lo, mut hi) = (f32::MAX, f32::MIN);
            for v in &l.vis {
                lo = lo.min(v.x);
                hi = hi.max(v.x + v.w);
            }
            if l.vis.is_empty()
                && let (Some(a), Some(b)) = (l.xs.first(), l.xs.last())
            {
                (lo, hi) = (*a, *b);
            }
            let hy = l.hyphen.map_or(0.0, |h| h.2);
            if hi >= lo {
                len = len.max(x.max(0.0) + hi - lo + hy + indents);
            }
        }
    }
    // A little slack, so laying the text out again at this length doesn't wrap it.
    len + 0.5
}

/// The table's style with its based-on chain merged.
fn table_style(ctx: &Ctx, t: &Table) -> Option<TableStyleProps> {
    ctx.doc.styles.table_style(t.props.style.as_deref()?)
}

/// The table's default cell margins: its own, else its style's, else Word's.
fn default_margins(t: &Table, style: Option<&TableStyleProps>) -> [f32; 4] {
    t.props.cell_margins.or(style.and_then(|s| s.parts.cell_margins)).unwrap_or(DEFAULT_MARGINS)
}

/// The margins (top, left, bottom, right; points) of cell `cell` of row `row`: its own, else the
/// table's defaults. The layout uses the left and right ones as they are (the app's ruler
/// measures a cell's indents from them) but gives every cell in a row the row's largest top and
/// bottom margins.
pub fn cell_margins(doc: &wordcraft_doc::Document, t: &Table, row: usize, cell: usize) -> [f32; 4] {
    let style = t.props.style.as_deref().and_then(|id| doc.styles.table_style(id));
    let defaults = default_margins(t, style.as_ref());
    t.rows.get(row).and_then(|r| r.cells.get(cell)).map_or(defaults, |cell| cell.props.resolved_margins(defaults))
}

/// The most paragraphs [`measure_table_columns`] lays out: a huge table is measured by its first
/// rows only, so AutoFit stays quick.
const MEASURE_BUDGET: usize = 4000;
/// The line length paragraphs are measured at: wide enough that nothing real wraps.
pub(crate) const MEASURE_WIDE: f32 = 15_840.0;
/// What an empty cell's text needs (about a paragraph mark), points.
const EMPTY_TEXT: f32 = 12.0;

/// What one paragraph needs: the longest run of text without a break opportunity (`min`) and
/// its longest line when nothing wraps (`max`), indents included.
fn measure_para(p: &wordcraft_doc::Paragraph, env: &crate::para::ParaEnv) -> (f32, f32) {
    use crate::para::ClKind;
    let pl = crate::para::layout_para(p, env);
    let rp = &pl.rp;
    let indents = rp.indent_left.max(0.0) + rp.indent_right.max(0.0) + rp.indent_first.max(0.0);
    let (mut word, mut min) = (0.0f32, 0.0f32);
    for c in &pl.clusters {
        match c.kind {
            ClKind::Text | ClKind::Object(_) => word += c.adv.max(0.0),
            ClKind::Marker => {}
            _ => {
                min = min.max(word);
                word = 0.0;
            }
        }
        if c.break_after {
            min = min.max(word);
            word = 0.0;
        }
    }
    min = min.max(word);
    let mut max = 0.0f32;
    for l in &pl.lines {
        let (mut lo, mut hi) = (f32::MAX, f32::MIN);
        for k in l.c0..l.c1 {
            let (Some(c), Some(a), Some(b)) = (pl.clusters.get(k), l.cl_left(k), l.cl_right(k)) else { continue };
            lo = lo.min(a.min(b));
            if !matches!(c.kind, ClKind::Space | ClKind::Marker | ClKind::LineBreak | ClKind::PageBreak | ClKind::ColumnBreak) {
                hi = hi.max(a.max(b));
            }
        }
        if hi > lo {
            max = max.max(hi - lo + l.hyphen.map_or(0.0, |h| h.2));
        }
    }
    let min = if min.is_finite() { min } else { 0.0 };
    let max = if max.is_finite() { max.max(min) } else { min };
    (min + indents, max + indents)
}

/// What each grid column of `t` needs for AutoFit to Contents, as (narrowest, widest) in points
/// with cell margins included: the narrowest fits each cell's longest word (text that can't
/// wrap), the widest fits every paragraph on one line. A cell spanning several columns spreads
/// what its columns lack over them. Paragraphs are laid out with the table style's formatting;
/// after [`MEASURE_BUDGET`] paragraphs the remaining rows are skipped.
pub fn measure_table_columns(doc: &wordcraft_doc::Document, t: &Table) -> Vec<(f32, f32)> {
    use wordcraft_doc::Block;
    let style = t.props.style.as_deref().and_then(|id| doc.styles.table_style(id));
    let margins_def = default_margins(t, style.as_ref());
    let ncols = grid_cols(t).clamp(1, wordcraft_doc::table::MAX_COLS);
    let fields = crate::FieldCtx::default();
    let mut cols = vec![(0.0f32, 0.0f32); ncols];
    // Cells spanning several columns: (first column, span, min, max), applied after the others.
    let mut spanned: Vec<(usize, usize, f32, f32)> = Vec::new();
    let mut budget = MEASURE_BUDGET;
    'rows: for (ri, row) in t.rows.iter().enumerate() {
        let mut g = row.first_grid();
        for cell in &row.cells {
            let span = cell.span();
            let margins = cell.props.resolved_margins(margins_def);
            let side = margins[1].max(0.0) + margins[3].max(0.0);
            let text = style.as_ref().map(|st| region_text(st, region_of(t, style.as_ref(), ri, g, span, ncols)));
            let env = crate::para::ParaEnv {
                doc,
                width: MEASURE_WIDE,
                label: None,
                fields: &fields,
                show_hidden: false,
                field_codes: false,
                hide_deleted: Default::default(),
                table: text.as_ref(),
                proofing: None,
                typing_word: None,
                // Measurement uses a fixed environment (like show_hidden/proofing above).
                numeral: crate::NumeralMode::default(),
                exclusions: &[],
                eq_number: 0,
                read_line_spacing: None,
                grid: crate::para::Grid::default(),
                fit_objects: false,
                fitted: &[],
                joined: false,
                format_from: None,
            };
            let (mut min, mut max) = (EMPTY_TEXT, EMPTY_TEXT);
            if cell.props.vmerge != VMerge::Continue && !cell.props.text_direction.is_turned() {
                for b in &cell.blocks {
                    match &**b {
                        Block::Para(p) => {
                            if budget == 0 {
                                break 'rows;
                            }
                            budget -= 1;
                            let (a, b) = measure_para(p, &env);
                            min = min.max(a);
                            max = max.max(b);
                        }
                        // A nested table keeps its own column widths.
                        Block::Table(inner) => {
                            let w: f32 = inner.grid.iter().filter(|w| w.is_finite()).map(|w| w.clamp(0.0, 1584.0)).sum();
                            min = min.max(w);
                            max = max.max(w);
                        }
                    }
                }
            }
            let (min, max) = ((min + side).min(1584.0), (max + side).min(1584.0));
            if span == 1 {
                if let Some(c) = cols.get_mut(g) {
                    c.0 = c.0.max(min);
                    c.1 = c.1.max(max);
                }
            } else {
                spanned.push((g, span, min, max));
            }
            g += span;
        }
        spanned.extend(row_gaps(row, g).map(|(g, span, w)| (g, span, w, w)));
    }
    for (g, span, min, max) in spanned {
        let Some(cs) = cols.get_mut(g..(g + span).min(ncols)) else { continue };
        if cs.is_empty() {
            continue;
        }
        let n = cs.len() as f32;
        let (have_min, have_max) = cs.iter().fold((0.0, 0.0), |(a, b), c| (a + c.0, b + c.1));
        for c in cs.iter_mut() {
            c.0 += ((min - have_min) / n).max(0.0);
            c.1 += ((max - have_max) / n).max(0.0);
            c.1 = c.1.max(c.0);
        }
    }
    // A column no cell starts in still needs room for its margins.
    let floor = margins_def[1].max(0.0) + margins_def[3].max(0.0) + EMPTY_TEXT;
    cols.iter_mut().for_each(|c| {
        c.0 = c.0.max(floor);
        c.1 = c.1.max(c.0);
    });
    cols
}

/// Column widths for AutoFit to Contents, the way Word shares the room: every column gets its
/// widest content when that all fits in `avail`; otherwise each gets its narrowest plus a share
/// of the remaining room in proportion to how much wider its content would like to be. When
/// even the narrowest widths don't fit, the columns keep them (the table runs past the margin,
/// as in Word).
pub fn autofit_widths(cols: &[(f32, f32)], avail: f32) -> Vec<f32> {
    let clean = |v: f32| if v.is_finite() { v.clamp(0.0, 1584.0) } else { 0.0 };
    let cols: Vec<(f32, f32)> = cols.iter().map(|&(a, b)| (clean(a), clean(b).max(clean(a)))).collect();
    let avail = clean(avail);
    let (sum_min, sum_max) = cols.iter().fold((0.0f32, 0.0f32), |(a, b), c| (a + c.0, b + c.1));
    if sum_max <= avail {
        return cols.iter().map(|c| c.1).collect();
    }
    if sum_min >= avail || sum_max <= sum_min {
        return cols.iter().map(|c| c.0).collect();
    }
    let k = (avail - sum_min) / (sum_max - sum_min);
    cols.iter().map(|c| c.0 + (c.1 - c.0) * k).collect()
}

/// The first cell's left margin: how far its text sits inside the table's edge.
pub(crate) fn first_cell_left_margin(ctx: &Ctx, t: &Table) -> f32 {
    first_cell_left_margin_in(t, default_margins(t, table_style(ctx, t).as_ref()))
}

fn first_cell_left_margin_in(t: &Table, def: [f32; 4]) -> f32 {
    t.rows.first().and_then(|r| r.cells.first()).map_or(def, |cell| cell.props.resolved_margins(def))[1]
}

/// What a table style gives the cells in one set of parts: shading, vertical alignment and each
/// part's cell borders, lowest precedence first.
struct RegionLook {
    fill: Option<Rgb>,
    v_align: Option<VAlign>,
    borders: Vec<(TablePart, Borders)>,
}

fn region_look(st: &TableStyleProps, region: Region) -> RegionLook {
    let mut out = RegionLook { fill: None, v_align: None, borders: Vec::new() };
    for part in region.iter() {
        let f = st.part(part);
        out.fill = f.fill.or(out.fill);
        out.v_align = f.v_align.or(out.v_align);
        // The whole table's borders are the table borders, applied on their own.
        if part != TablePart::WholeTable
            && let Some(b) = f.borders
        {
            out.borders.push((part, b));
        }
    }
    out
}

/// A cell's borders from the table style's parts it is in ([`wordcraft_doc::styles::part_borders`]).
fn region_borders(parts: &[(TablePart, Borders)], rows: (usize, usize), edges: (bool, bool)) -> Borders {
    wordcraft_doc::styles::part_borders(parts, rows, edges)
}

struct CellBox {
    items: Vec<Placed>,
    h: f32,
    x: f32,
    w: f32,
    valign: VAlign,
    fill: Option<Rgb>,
    borders: Borders,
    vmerge: VMerge,
    margins: [f32; 4],
    g: usize,
    span: usize,
    /// Turned text: `items` are still in the turned frame (placed in the second pass).
    turned: Option<Turned>,
    /// Where the content ends below the cell's top (before vertical alignment).
    end: f32,
    /// The border the cell would have at its top in the table's first row, and how much wider
    /// its band is than the one the cell's content is laid out under (see [`PageTop`]).
    opening: Option<Border>,
    lift: f32,
    open_band: f32,
}

struct TableFrame {
    ncols: usize,
    colx: Vec<f32>,
    acc: f32,
    total: f32,
    margins_def: [f32; 4],
    tborders: Borders,
    rtl: bool,
    x: f32,
}

/// The table's borders: its style's, overlaid by its own side by side.
fn table_borders(t: &Table, style: Option<&TableStyleProps>) -> Borders {
    let mut borders = style.and_then(|s| s.parts.borders).unwrap_or_default();
    if let Some(own) = t.props.borders {
        borders.overlay(&own);
    }
    borders
}

/// What of the width it is given a table whose width comes from its columns cannot use
/// (measured on Word with synthetic documents: the table start-aligned, centred and end-aligned,
/// floating, in a text box, in a cell and in a section's column):
/// - from Word 2013's layout on (compatibility mode 15), its indent and the outer halves of its
///   outer borders, which stand inside the margins;
/// - before it, its indent less its outer cell margins: the table starts its first cell's start
///   margin before the margin and may run its last cell's end margin past the other one, its
///   borders centred on those edges.
///
/// A centred, end-aligned or floating table has no indent: a floating one has the same room
/// wherever it is put, and runs off the page from there.
fn outside(ctx: &Ctx, t: &Table, margins_def: [f32; 4], tborders: &Borders) -> f32 {
    let placed = t.props.float.is_some() || matches!(t.props.align, Some(Align::Center | Align::Right));
    let indent = if placed { 0.0 } else { t.props.indent.unwrap_or(0.0) };
    let row = t.rows.first();
    let (first, last) = (row.and_then(|r| r.cells.first()), row.and_then(|r| r.cells.last()));
    if ctx.doc.settings.compat_mode >= 15 {
        let half =
            |own: Option<Border>, table: Option<Border>| own.or(table).filter(Border::is_visible).map_or(0.0, |b| b.width.clamp(0.0, 12.0) / 2.0);
        let start = half(first.and_then(|c| c.props.borders.and_then(|b| b.left)), tborders.left);
        let end = half(last.and_then(|c| c.props.borders.and_then(|b| b.right)), tborders.right);
        indent + start + end
    } else {
        let margins = |c: Option<&wordcraft_doc::Cell>| c.map_or(margins_def, |c| c.props.resolved_margins(margins_def));
        indent - margins(first)[1] - margins(last)[3]
    }
}

/// The room a table whose width comes from its columns has in `avail`: Word narrows the table
/// to it (see [`outside`]).
fn own_room(ctx: &Ctx, t: &Table, avail: f32, margins_def: [f32; 4], tborders: &Borders) -> f32 {
    let room = avail - outside(ctx, t, margins_def, tborders);
    if room.is_finite() && room > 0.0 { room } else { avail }
}

/// The columns of a table whose width comes from its columns, as Word takes them, whatever the
/// saved grid says: each as wide as the widest of the cells that occupy it alone, and what a
/// cell over several columns lacks goes to the last of them. An automatic cell asks for
/// nothing. (Measured: cells of 100 and 250 pt over a grid of 150 and 332 make a 350 pt table;
/// rows giving a column 50 and 60 pt make it 60; a 200 pt cell over columns of 50 and 60 makes
/// them 50 and 150.) `None`, the grid standing, when a cell gives a percentage or a width that
/// is no number, or a column has no cell of its own with a width.
fn cell_widths(t: &Table, ncols: usize) -> Option<Vec<f32>> {
    let mut widths = vec![0.0f32; ncols];
    let mut spans = Vec::new();
    for row in &t.rows {
        let mut g = row.first_grid();
        for cell in &row.cells {
            let span = cell.span();
            if cell.props.width_pct.is_some() {
                return None;
            }
            match cell.props.width {
                Some(w) if w.is_finite() && w > 0.0 && span == 1 => {
                    let col = widths.get_mut(g)?;
                    *col = col.max(w.min(UNBOUNDED));
                }
                Some(w) if w.is_finite() && w > 0.0 => spans.push((g, span, w.min(UNBOUNDED))),
                Some(w) if !w.is_finite() => return None,
                _ => {}
            }
            g = g.saturating_add(span);
        }
    }
    if widths.iter().any(|w| *w <= 0.0) {
        return None;
    }
    // Left to right by their last columns: a cell over several columns is settled once the
    // columns before its last one are, so the order of the rows doesn't change the result.
    spans.sort_by_key(|&(g, span, _)| g.saturating_add(span));
    for (g, span, w) in spans {
        let cols = widths.get_mut(g..g.saturating_add(span).min(ncols))?;
        let lack = w - cols.iter().sum::<f32>();
        if lack > 0.0
            && let Some(last) = cols.last_mut()
        {
            *last += lack;
        }
    }
    Some(widths)
}

/// The table's column widths before autofit: its grid, or equal shares of `avail` without one,
/// then the cells' absolute and percentage widths. Nested measurement needs the same preferred
/// weights as layout before sharing span minima.
fn preferred_grid(t: &Table, avail: f32) -> Vec<f32> {
    let ncols = grid_cols(t).max(1);
    let mut grid: Vec<f32> = if t.grid.len() == ncols {
        // Grid units can be narrower than a text box, including omitted row-end columns.
        t.grid.iter().copied().map(wordcraft_doc::table::grid_col_width).collect()
    } else {
        vec![avail / ncols as f32; ncols]
    };
    apply_cell_widths(t, &mut grid);
    apply_pct_widths(t, &mut grid, avail);
    grid
}

fn table_frame(ctx: &mut Ctx, t: &Table, avail: f32, depth: usize, style: Option<&TableStyleProps>) -> TableFrame {
    let ncols = grid_cols(t).max(1);
    // A top-level table in an inherited header or footer takes its share of the defining
    // section's width (`Ctx::pct_base`).
    let pct_base = if depth <= 1 { ctx.pct_base.unwrap_or(avail) } else { avail };
    // The style's borders, overlaid by the table's own side by side.
    let mut tborders = style.and_then(|s| s.parts.borders).unwrap_or_default();
    if let Some(own) = t.props.borders {
        tborders.overlay(&own);
    }
    // The first row's outer start (left) or end (right) border as cell `ci` draws it in
    // `layout_table`: its own, else the row's exceptions (`w:tblPrEx`), the table style's
    // conditional parts, the table's.
    let edge_border = |row: &wordcraft_doc::Row, ci: usize, end: bool| -> Option<Border> {
        let cell = row.cells.get(ci)?;
        let g = row.first_grid() + row.cells.iter().take(ci).map(|c| c.span()).sum::<usize>();
        let span = cell.span();
        let edges = (g == row.first_grid(), g + span >= ncols.saturating_sub(row.grid_after()));
        let rb = style
            .map(|st| region_borders(&region_look(st, region_of(t, Some(st), 0, g, span, ncols)).borders, (0, t.rows.len()), edges))
            .unwrap_or_default();
        let row_b = row.props.exceptions.as_ref().and_then(|e| e.borders).unwrap_or_default();
        let cb = cell.props.borders.unwrap_or_default();
        // A side that isn't at the row's edge (a first row ending before the last grid column,
        // without `gridAfter`) is drawn with the inside line, as `layout_table` does.
        match (end, edges) {
            (true, (_, true)) => cb.right.or(row_b.right).or(rb.right).or(tborders.right),
            (true, (_, false)) => cb.right.or(row_b.inside_v).or(rb.inside_v).or(tborders.inside_v),
            (false, (true, _)) => cb.left.or(row_b.left).or(rb.left).or(tborders.left),
            (false, (false, _)) => cb.left.or(row_b.inside_v).or(rb.inside_v).or(tborders.inside_v),
        }
    };
    let (start_border, end_border) =
        t.rows.first().map_or((tborders.left, tborders.right), |r| (edge_border(r, 0, false), edge_border(r, r.cells.len().saturating_sub(1), true)));
    // Half of a visible outer border: the part of it outside the edge it is centred on.
    let outer_half = |b: Option<Border>| b.filter(Border::is_visible).map_or(0.0, |b| b.width.clamp(0.0, 12.0) / 2.0);
    let (start_half, end_half) = (outer_half(start_border), outer_half(end_border));
    let new_borders = ctx.doc.settings.compat_mode >= 15;
    let target = match (t.props.width_pct, t.props.width) {
        // Word keeps a percentage past 100%; the cap only bounds hostile input. From Word 2013
        // (compatibility mode 15) the columns are that share of the room left after the halves
        // of the outer borders standing outside the edges: 50% of 451.3pt with 6pt lines is
        // 222.65pt. A width in points is the columns' own (measured in Word for Windows, 25% to
        // 120%, equal and unequal lines).
        (Some(p), _) if p > 0.0 => {
            // integ (on #5181, measured in Word to a twentieth of a point by which line of text
            // still fits a one-cell table): each half border counts in whole twentieths, halves
            // up, and so does the table's width. Between margins 9921 apart a table of 100% is
            // 9921 wide without borders, 9915 with borders of 0.25 pt, 9911 with 0.5, 9909 with
            // 0.625, 9905 with 0.75, 9899 with 1.125, 9895 with 1.25 and 9891 with 1.5 pt; one
            // of 90% with 0.75 pt borders is 8915 (8914.5 exactly), of 75% 7429, of 33.32% 3300.
            let twips = |w: f64| (w + 0.5 + 1e-6).floor();
            let half = |w: f32| twips(f64::from(w) * 20.0);
            let room = if new_borders {
                (twips(f64::from(pct_base) * 20.0) - half(start_half) - half(end_half)).max(0.0)
            } else {
                twips(f64::from(pct_base) * 20.0)
            };
            // The share in whole fiftieths of a percent, as the file has it: half a twentieth
            // more is then told from just short of it (90% of 9905 is 8914.5, and Word's 8915).
            let fiftieths = (f64::from(p.min(MAX_WIDTH_SHARE * 100.0)) * 50.0).round();
            Some((twips(room * fiftieths / 5000.0) / 20.0) as f32)
        }
        (_, Some(w)) if w > 0.0 => Some(w),
        _ => None,
    };
    // Whether the table's width comes from its columns (no `w:tblW` of its own, not fixed).
    let by_columns = target.is_none() && !t.props.fixed;
    let mut grid = preferred_grid(t, avail);
    if by_columns && let Some(widths) = cell_widths(t, ncols) {
        grid = widths;
    }
    let mut total: f32 = grid.iter().sum();
    if let Some(tw) = target {
        if total > 0.0 && total < 1.0 {
            // Divide first: a tiny positive total can overflow the scale factor.
            grid.iter_mut().for_each(|w| *w = (*w / total) * tw);
        } else {
            let k = tw / total.max(1.0);
            grid.iter_mut().for_each(|w| *w *= k);
        }
        total = tw;
        // Cells that give percentages share out the table's own width, whatever the grid's was,
        // in whole twentieths of a point.
        if let Some(pcts) = pct_columns(t, &grid) {
            let sum: f32 = pcts.iter().sum();
            if sum.is_finite() && sum > 0.0 && sum <= 100.0 + MORE_THAN_THE_TABLE {
                grid.copy_from_slice(&whole_twentieths(&pcts, sum, tw));
                total = grid.iter().sum();
            }
        }
    }
    let margins_def = default_margins(t, style);
    let tborders = table_borders(t, style);
    // An autofit table whose width comes from its columns (no `w:tblW` of its own) is squeezed
    // into its room when they add up to more, however little; the preferred widths are kept for
    // `autofit` to share the room out by. A table that sets its own width keeps it, past the
    // margin and even past the page (Word, observed with synthetic documents: 1.1 to 2 times the
    // text area).
    // Cells that give percentages share the table's width: those are narrowed in proportion, and
    // their room is `apply_pct_widths`'s, not narrowed by the outer borders (not measured here).
    let shares = || t.rows.iter().any(|r| r.cells.iter().any(|c| c.props.width_pct.is_some()));
    let room = if by_columns && !shares() { own_room(ctx, t, avail, margins_def, &tborders) } else { avail };
    let preferred = (by_columns && !shares()).then(|| grid.clone());
    if by_columns && total > room + 0.01 {
        let k = room / total.max(1.0);
        grid.iter_mut().for_each(|w| *w *= k);
        total = room;
    }
    // The reading view reflows to its column, so even a table with its own width fits it (#7988).
    if ctx.opts.view == ViewMode::Read && total > avail && avail > 0.0 {
        let k = avail / total;
        grid.iter_mut().for_each(|w| *w *= k);
        total = avail;
    }
    if !t.props.fixed {
        // Measuring lays paragraphs out once more; it mustn't count their equations twice.
        let eq_count = ctx.eq_count;
        let content = column_content(ctx, t, style, depth, &grid);
        ctx.eq_count = eq_count;
        if let Some(content) = content {
            autofit(&mut grid, &content, t, room, preferred.as_deref(), target);
            // Never wider than the room it had, however long an unbreakable word.
            let fitted: f32 = grid.iter().sum();
            let cap = room.max(total);
            if fitted > cap {
                grid.iter_mut().for_each(|w| *w *= cap / fitted);
            }
            total = grid.iter().sum();
        }
    }
    let mut colx = Vec::with_capacity(ncols + 1);
    let mut acc = 0.0;
    for w in &grid {
        colx.push(acc);
        acc += w;
    }
    colx.push(acc);
    // Word 2013 and later (compatibility mode 15) put the table's border at the margin (plus its
    // indent); earlier modes line the first cell's text up with it instead.
    let indent = t.props.indent.unwrap_or(0.0);
    // A right-to-left table (`w:bidiVisual`) mirrors: its first column stands at the right, its
    // start alignment and indent are measured from the right margin, and each cell's start
    // (left) margin and border are on its right.
    let rtl = t.props.bidi_visual;
    // How far in from the start margin the table's edge sits when it is start-aligned.
    let start_offset = if new_borders {
        // The border is centred on the edge, so half of it sits outside: Word moves the table in
        // by that half.
        indent + start_half
    } else {
        indent - first_cell_left_margin_in(t, margins_def)
    };
    // The reading view fits the table into what the start offset leaves of the column, mirrored or not (#7988).
    let room = (avail - start_offset.max(0.0)).max(1.0);
    if ctx.opts.view == ViewMode::Read && acc > room && !matches!(t.props.align, Some(Align::Center | Align::Right)) {
        let k = room / acc;
        colx.iter_mut().for_each(|c| *c *= k);
        acc = room;
        total = room;
    }

    // Likewise at the right margin: Word 2013+ puts an end-aligned table's end border's outer edge
    // on it (measured in Word for Windows, tables of a percentage or a width in points). A
    // right-to-left table aligned to the end (the left margin) keeps its edge on the margin
    // whatever its borders (measured too).
    let end_offset = if new_borders { end_half } else { 0.0 };
    let x = match (t.props.align, rtl) {
        // Word 2013+ centres a left-to-right table's outer edges, its borders' outer halves included
        // (measured in Word for Windows, a percentage or a width in points, unequal lines).
        (Some(Align::Center), false) if new_borders => (avail - total + start_half - end_half) / 2.0,
        (Some(Align::Center), _) => (avail - total) / 2.0,
        // End alignment: the right margin, or the left one in a right-to-left table.
        (Some(Align::Right), false) => avail - total - end_offset,
        (Some(Align::Right), true) => 0.0,
        (_, true) => avail - total - start_offset,
        (_, false) => start_offset,
    };
    // The reading view has no margin to hang a negative indent into: keep the table inside the column (#8020).
    // The clamp also pulls in an over-large positive indent. A table wider than the column keeps its start edge.
    let x = if ctx.opts.view == crate::ViewMode::Read {
        if total > avail { if rtl { avail - total } else { 0.0 } } else { x.clamp(0.0, avail - total) }
    } else {
        x
    };
    TableFrame { ncols, colx, acc, total, margins_def, tborders, rtl, x }
}

/// The style of the mark that ends a table row. Measured in Word for Windows: for contextual
/// spacing the mark counts as a paragraph in the default paragraph style, so a paragraph in
/// that style beside it (the last one of the row's last cell, the first one of the next row's
/// first cell, the one after the table) gives up its space on that side, and one in another
/// style keeps it.
pub(crate) const ROW_END_STYLE: &str = "Normal";

/// The style `style` compares as for contextual spacing: Word formats a paragraph naming a style
/// the document lacks as the default one, and treats it as that style beside its neighbours.
pub(crate) fn known_style<'a>(doc: &wordcraft_doc::Document, style: &'a str) -> &'a str {
    if doc.styles.get(style).is_some() { style } else { ROW_END_STYLE }
}

fn para_style<'a>(doc: &wordcraft_doc::Document, p: &'a Paragraph) -> &'a str {
    p.props.style.as_deref().map_or(ROW_END_STYLE, |style| known_style(doc, style))
}

/// The style of the first paragraph of table `t` in document order: that of its first cell,
/// which may start with a table of its own.
pub(crate) fn first_style<'a>(doc: &wordcraft_doc::Document, t: &'a Table) -> Option<&'a str> {
    first_style_in(doc, &t.rows.first()?.cells.first()?.blocks)
}

fn first_style_in<'a>(doc: &wordcraft_doc::Document, mut blocks: &'a Blocks) -> Option<&'a str> {
    // Nested tables: bounded like their layout.
    for _ in 0..8 {
        match &**blocks.first()? {
            Block::Para(p) => return Some(para_style(doc, p)),
            Block::Table(t) => blocks = &t.rows.first()?.cells.first()?.blocks,
        }
    }
    None
}

/// The style of the last paragraph of `blocks` in document order: after a table comes the mark
/// ending its last row.
fn last_style<'a>(doc: &wordcraft_doc::Document, blocks: &'a Blocks) -> Option<&'a str> {
    match &**blocks.last()? {
        Block::Para(p) => Some(para_style(doc, p)),
        Block::Table(_) => Some(ROW_END_STYLE),
    }
}

/// The paragraphs beside cell `ci` of row `ri` in document order, for contextual spacing
/// (measured in Word for Windows, see `docs/layout-parity.md`): before it the last paragraph of
/// the cell before it in the row, after it the first paragraph of the cell after it. The row's
/// first cell follows the mark ending the row above, or the paragraph before the table
/// (`before`); its last cell is followed by its own row's mark.
fn beside_cell<'a>(doc: &wordcraft_doc::Document, t: &'a Table, (ri, ci): (usize, usize), before: Option<&'a str>) -> Around<'a> {
    let Some(row) = t.rows.get(ri) else { return Around::default() };
    Around {
        before: match (ri, ci.checked_sub(1)) {
            (_, Some(left)) => row.cells.get(left).and_then(|c| last_style(doc, &c.blocks)),
            (0, None) => before,
            (_, None) => Some(ROW_END_STYLE),
        },
        after: match row.cells.get(ci + 1) {
            Some(next) => first_style_in(doc, &next.blocks),
            None => Some(ROW_END_STYLE),
        },
    }
}

/// Lay out table `t`. `before` is the style of the paragraph before the table in document order,
/// when the table follows one in the text flow.
pub fn layout_table(ctx: &mut Ctx, story: StoryRef, t: &Table, path: &[u32], avail: f32, depth: usize, before: Option<&str>) -> TableLayout {
    let style = table_style(ctx, t);
    // Cell text formatting and looks per set of style parts, built once per table.
    let mut cell_text: Vec<(Region, CellText)> = Vec::new();
    let mut looks: Vec<(Region, RegionLook)> = Vec::new();
    let TableFrame { ncols, colx, acc, total, margins_def, tborders, rtl, x } = table_frame(ctx, t, avail, depth, style.as_ref());
    let nrows = t.rows.len();
    // First pass: lay out every cell's content.

    let mut rows: Vec<Vec<CellBox>> = Vec::with_capacity(nrows);
    let mut heights: Vec<f32> = Vec::with_capacity(nrows);
    let mut bottoms: Vec<f32> = Vec::with_capacity(nrows);
    let mut edges: Vec<f32> = Vec::with_capacity(nrows);
    let mut floors: Vec<f32> = Vec::with_capacity(nrows);
    let mut inners: Vec<Vec<InnerRow>> = Vec::with_capacity(nrows);
    let mut leasts: Vec<Option<f32>> = Vec::with_capacity(nrows);
    for (ri, row) in t.rows.iter().enumerate() {
        let mut g = row.first_grid();
        let mut cells = Vec::with_capacity(row.cells.len());
        let mut rh = 0.0f32;
        // The tallest cell margins plus border bands in the row.
        let mut row_insets = 0.0f32;
        let mut row_below = 0.0f32;
        let mut row_edge = 0.0f32;
        // The rows of the tables in the row's cells.
        let mut row_inner: Vec<InnerRow> = Vec::new();
        // Every cell an empty one with a hidden end-of-cell mark: the row is only its borders.
        let mut collapsed = true;
        // Word gives every cell in a row the row's largest top and bottom margins: a cell without
        // its own lines up with a neighbour that has 5.65pt ones.
        let (row_top, row_bottom) = row
            .cells
            .iter()
            .map(|c| c.props.resolved_margins(margins_def))
            .fold((0.0f32, 0.0f32), |(top, bottom), m| (top.max(m[0]), bottom.max(m[2])));
        // The row's cells' borders first: every cell of a row keeps clear of the row's widest
        // border over it, and in the last row of the widest one under it, as it shares the row's
        // largest margins. Measured in Word for Windows: under a 3 pt border over one cell of a
        // row, the text of its neighbour without a border starts 3 pt lower too; so it does
        // beside a cell that continues a vertical merge and has the table's inside border.
        let mut row_borders_of: Vec<Borders> = Vec::with_capacity(row.cells.len());
        let mut openings: Vec<Option<Border>> = Vec::with_capacity(row.cells.len());
        let (mut band_t, mut band_b, mut band_o) = (0.0f32, 0.0f32, 0.0f32);
        let mut at = row.first_grid();
        for cell in &row.cells {
            let (g, span) = (at, cell.span());
            at += span;
            let region = region_of(t, style.as_ref(), ri, g, span, ncols);
            // Conditional formatting, later parts winning (ECMA-376 §17.7.6): whole table, column
            // bands, row bands, first/last column, header/total row, corner cells.
            if let Some(st) = &style
                && !cell_text.iter().any(|(r, _)| *r == region)
            {
                cell_text.push((region, region_text(st, region)));
                looks.push((region, region_look(st, region)));
            }
            let look = looks.iter().find(|(r, _)| *r == region).map(|(_, l)| l);
            // Effective borders: cell > table (outer vs inside).
            let tb = tborders;
            let edge =
                |own: Option<Border>, outer: bool, outer_b: Option<Border>, inner_b: Option<Border>| own.or(if outer { outer_b } else { inner_b });
            let cb = cell.props.borders.unwrap_or_default();
            // A row's table property exceptions (`w:tblPrEx`) override the table's borders for its cells.
            let row_borders = row.props.exceptions.as_ref().and_then(|e| e.borders).unwrap_or_default();
            // A row that skips grid columns (`w:gridBefore`/`w:gridAfter`) has its edge at its own
            // first and last cell.
            let (first_g, last_g) = (g == row.first_grid(), g + span >= ncols.saturating_sub(row.grid_after()));
            let rb = look.map(|l| region_borders(&l.borders, (ri, nrows), (first_g, last_g))).unwrap_or_default();
            let mut borders = Borders {
                top: edge(cb.top.or(if ri == 0 { row_borders.top } else { row_borders.between }).or(rb.top), ri == 0, tb.top, tb.between),
                bottom: edge(
                    cb.bottom.or(if ri + 1 == nrows { row_borders.bottom } else { row_borders.between }).or(rb.bottom),
                    ri + 1 == nrows,
                    tb.bottom,
                    tb.between,
                ),
                left: edge(
                    cb.left.or(if first_g { row_borders.left } else { row_borders.inside_v }).or(if first_g { rb.left } else { rb.inside_v }),
                    first_g,
                    tb.left,
                    tb.inside_v,
                ),
                right: edge(
                    cb.right.or(if last_g { row_borders.right } else { row_borders.inside_v }).or(if last_g { rb.right } else { rb.inside_v }),
                    last_g,
                    tb.right,
                    tb.inside_v,
                ),
                between: None,
                inside_v: None,
            };
            // The logical start (left) and end (right) borders, drawn mirrored in an RTL table.
            if rtl {
                std::mem::swap(&mut borders.left, &mut borders.right);
            }
            // Where the row starts, or goes on, at the top of a page Word opens it with the border
            // it would have as the table's first row: the cell's own top border, else the table's.
            // Neither the inside border nor the border under the row above is drawn there
            // (measured in Word for Windows: with 0.5 pt inside borders and a 3 pt border round the
            // table the text starts 3 pt under the page's top; with inside borders alone, at it).
            let opening = cb.top.or(row_borders.top).or(tb.top);
            openings.push(opening);
            band_o = band_o.max(opening.as_ref().map_or(0.0, border_band));
            // Word keeps the cell's text clear of its top border (and the last row's of its bottom
            // border): the room the border takes ([`border_band`]) sits on top of the cell margin.
            let band = |b: Option<Border>| b.as_ref().map_or(0.0, border_band);
            let (top, bottom) = (band(borders.top), if ri + 1 == nrows { band(borders.bottom) } else { 0.0 });
            // The edge shared with the row above takes the room of the wider of the two borders on
            // it, this cell's top one and the bottom ones of the cells above it (measured in Word
            // for Windows: a double 0.5 pt border under a row and a single 0.25 pt one over the
            // next take 1.5 pt, whichever cell has which).
            let top = if cell.props.vmerge == VMerge::Continue {
                top
            } else {
                rows.last()
                    .into_iter()
                    .flatten()
                    .filter(|above| above.g < g + span && g < above.g + above.span)
                    .filter(|above| {
                        above.vmerge == VMerge::None
                            || !t.cell_at_grid(ri, above.g).is_some_and(|ci| {
                                t.grid_col(ri, ci) == above.g && row.cells.get(ci).is_some_and(|c| c.props.vmerge == VMerge::Continue)
                            })
                    })
                    .map(|above| band(above.borders.bottom))
                    .fold(top, f32::max)
            };
            band_t = band_t.max(top);
            band_b = band_b.max(bottom);
            row_borders_of.push(borders);
        }
        for (ci, cell) in row.cells.iter().enumerate() {
            let span = cell.span();
            let x0 = colx.get(g).copied().unwrap_or(acc);
            let x1 = colx.get((g + span).min(ncols)).copied().unwrap_or(acc);
            // Right to left: grid columns run from the right edge, and the start (left) margin
            // is on the cell's right.
            let (x0, x1) = if rtl { ((acc - x1).max(0.0), (acc - x0).max(0.0)) } else { (x0, x1) };
            let m = cell.props.resolved_margins(margins_def);
            let margins = if rtl { [row_top, m[3], row_bottom, m[1]] } else { [row_top, m[1], row_bottom, m[3]] };
            let cw = (x1 - x0 - margins[1] - margins[3]).max(4.0);
            let region = region_of(t, style.as_ref(), ri, g, span, ncols);
            let look = looks.iter().find(|(r, _)| *r == region).map(|(_, l)| l);
            let fill = cell.props.shading.or(look.and_then(|l| l.fill));
            let text = cell_text.iter().find(|(r, _)| *r == region).map(|(_, c)| c);
            let mut cpath = path.to_vec();
            cpath.push(ri as u32);
            cpath.push(ci as u32);
            let borders = row_borders_of.get(ci).copied().unwrap_or_default();
            let band = |b: Option<Border>| b.as_ref().map_or(0.0, border_band);
            let insets = margins[0] + margins[2] + band_t + band_b;
            let turn = cell.props.text_direction;
            let mut turned = None;
            let around = beside_cell(ctx.doc, t, (ri, ci), before);
            let (items, h) = if cell.props.vmerge == VMerge::Continue {
                (Vec::new(), 0.0)
            } else if turn.is_turned() {
                collapsed = false;
                // Turned text: its lines run along the cell's height. An exact row height sets
                // their length; otherwise they get the length the text needs unwrapped and the row
                // grows to fit (the second pass lays them out again if the row ends up taller).
                let snap = (ctx.counters.clone(), ctx.eq_count);
                let len = match (row.props.height, row.props.height_rule) {
                    (Some(h), HeightRule::Exact) if h > 0.0 => (h + row_bottom - insets).clamp(4.0, TURNED_LIMIT),
                    _ => {
                        let probe =
                            layout_box(ctx, BoxInput { around, ..BoxInput::cell(story, &cell.blocks, &cpath, TURNED_MAX, text, depth) }).items;
                        (ctx.counters, ctx.eq_count) = (snap.0.clone(), snap.1);
                        natural_length(&probe).clamp(4.0, TURNED_MAX)
                    }
                };
                let BoxLayout { items, height, floats_bottom, .. } =
                    layout_box(ctx, BoxInput { around, ..BoxInput::cell(story, &cell.blocks, &cpath, len, text, depth) });
                let across = height.max(floats_bottom);
                turned = Some(Turned { turn, len, across, snap, region, ci, top: margins[0] + band_t });
                (items, len)
            } else {
                let BoxLayout { mut items, mut height, floats_bottom, last_top, inner, mark_top, .. } = layout_box(
                    ctx,
                    BoxInput {
                        context: BoxContext::Cell {
                            text,
                            left: -margins[1],
                            right: x1 - x0 - margins[1],
                            clamp: true,
                            left_line: borders.left.filter(Border::is_visible).map_or(0.0, |b| b.width.clamp(0.0, 12.0)),
                        },
                        around,
                        ..BoxInput::cell(story, &cell.blocks, &cpath, cw, text, depth)
                    },
                );
                row_inner.extend(inner);
                // A hidden end-of-cell mark: an empty last paragraph takes no room (Word for
                // Windows: a row of empty such cells is only its borders). Nor does one right
                // after a table in the cell: the cell ends where that table does, whatever the
                // paragraph's font size, spacing, shading or borders (`ends_with_table`).
                let empty_last = cell.blocks.last().and_then(|b| b.as_para()).is_some_and(|p| p.text.is_empty());
                if empty_last && (cell.props.hide_mark || ends_with_table(&cell.blocks)) {
                    height = last_top;
                }
                if !(empty_last && cell.props.hide_mark) {
                    collapsed = false;
                    // Nor does the mark's own line after a closing line break, with the space
                    // after (Word: "text<w:br/>¶" rows are as tall as their text, 0 or 12pt after).
                    if let Some(top) = mark_top.filter(|_| cell.props.hide_mark) {
                        height = top;
                    }
                }
                for it in &mut items {
                    it.translate(x0 + margins[1], margins[0] + band_t);
                }
                // The cell grows to hold its floating tables.
                (items, height.max(floats_bottom))
            };
            let h = h + insets;
            let end = h - margins[2] - band_b;
            if cell.props.vmerge != VMerge::Restart {
                rh = rh.max(h);
            }
            row_insets = row_insets.max(insets);
            row_below = row_below.max(margins[2] + band_b);
            if ri + 1 < nrows {
                // Where a page ends under this row Word closes the table with the border the row
                // would have as its last one: the cell's own bottom border, else the table's.
                // The row needs room for that one; the inside border under it is not drawn there
                // (measured in Word for Windows: with 0.5 pt inside borders and a 3 pt border
                // round the table, the last row on a page ends 3 pt above the margin; with inside
                // borders alone it ends at the margin).
                let row_ex = row.props.exceptions.as_ref().and_then(|e| e.borders).unwrap_or_default();
                let closing = cell.props.borders.unwrap_or_default().bottom.or(row_ex.bottom).or(tborders.bottom);
                row_edge = row_edge.max(band(closing));
            }
            cells.push(CellBox {
                items,
                h,
                x: x0,
                w: x1 - x0,
                // The style's vertical alignment unless the cell has its own.
                // The cell's own alignment, even Top, beats the table style's.
                valign: cell.props.valign.or_else(|| look.and_then(|l| l.v_align)).unwrap_or_default(),
                fill,
                borders,
                vmerge: cell.props.vmerge,
                margins,
                g,
                span,
                turned,
                end,
                opening: openings.get(ci).copied().flatten(),
                lift: band_o - band_t,
                open_band: band_o,
            });
            g += span;
        }
        // A table inside a cell: how each of its rows opens at the top of a page, for the split
        // of the row around it (when its cells agree; an exact height keeps its band).
        if depth > 1 && !(row.props.height_rule == HeightRule::Exact && row.props.height.is_some_and(|h| h > 0.0)) {
            let lift = cells.first().map_or(0.0, |c| c.lift);
            if lift.is_finite() && cells.iter().all(|c| c.vmerge != VMerge::Continue && (c.lift - lift).abs() < 0.01) {
                let band = cells.iter().map(|c| c.opening.filter(Border::is_visible).map_or(0.0, |b| b.width.clamp(0.0, 12.0))).fold(0.0, f32::max);
                ctx.row_tops
                    .insert((story, path.to_vec(), ri), RowTop { lift, top: row_top + band, borders: cells.iter().map(|c| c.opening).collect() });
            } else {
                ctx.row_tops.remove(&(story, path.to_vec(), ri));
            }
        }
        // Word adds the cells' top and bottom margins and border bands to an at-least row height:
        // a 30pt row with 5pt margins and 0.5pt borders is 40.5pt tall even when its text needs less.
        // An exact height gains only the bottom margin: it runs from the top border to the bottom
        // of the text area (a 35pt row with 4pt margins steps 39pt).
        let rh = match (row.props.height, row.props.height_rule) {
            (Some(h), HeightRule::Exact) if h > 0.0 => h + row_bottom,
            (Some(h), _) if h > 0.0 => rh.max(h + row_insets),
            _ => rh,
        };
        // A part of an at-least row that goes on to another page is that tall as well, with the
        // cells' margins and the bands of the borders around it there: the table's top border,
        // which Word draws at the top of the part whatever the row's own top border is, and the
        // last row's bottom border.
        let top_band = tborders.top.filter(Border::is_visible).map_or(0.0, |b| b.width.clamp(0.0, 12.0));
        floors.push(match (row.props.height, row.props.height_rule) {
            (Some(h), HeightRule::AtLeast) if h > 0.0 => h + row_top + row_below + top_band,
            _ => 0.0,
        });
        bottoms.push(row_below);
        edges.push(row_edge);
        inners.push(row_inner);
        leasts.push(row.props.height.filter(|h| *h > 0.0 && row.props.height_rule == HeightRule::AtLeast).map(|h| h + row_insets));
        heights.push(if collapsed && !cells.is_empty() { rh.max(0.0) } else { rh.max(4.0) });
        rows.push(cells);
    }
    grow_vertical_merges(&rows, &mut heights);
    finish_table_rows(ctx, TableRows { story, table: t, path, depth, cell_text, rows, heights, bottoms, edges, floors, inners, leasts, x, total, before })
}

fn grow_vertical_merges(rows: &[Vec<CellBox>], heights: &mut [f32]) {
    // Vertically merged cells: grow the last row of the merge if the content is taller.
    for ri in 0..rows.len() {
        let restarts: Vec<(usize, f32, usize)> =
            rows.get(ri).map(|r| r.iter().filter(|c| c.vmerge == VMerge::Restart).map(|c| (c.g, c.h, c.span)).collect()).unwrap_or_default();
        for (g, h, _) in restarts {
            let mut end = ri;
            while rows.get(end + 1).is_some_and(|r| r.iter().any(|c| c.g == g && c.vmerge == VMerge::Continue)) {
                end += 1;
            }
            let have: f32 = heights.get(ri..=end).map(|s| s.iter().sum()).unwrap_or(0.0);
            if h > have
                && let Some(last) = heights.get_mut(end)
            {
                *last += h - have;
            }
        }
    }
}

struct TableRows<'a> {
    story: StoryRef,
    table: &'a Table,
    path: &'a [u32],
    depth: usize,
    cell_text: Vec<(Region, CellText)>,
    rows: Vec<Vec<CellBox>>,
    heights: Vec<f32>,
    bottoms: Vec<f32>,
    edges: Vec<f32>,
    floors: Vec<f32>,
    inners: Vec<Vec<InnerRow>>,
    leasts: Vec<Option<f32>>,
    x: f32,
    total: f32,
    /// The style of the paragraph before the table (see [`layout_table`]).
    before: Option<&'a str>,
}

/// Place the laid-out cells of every row: vertical alignment, turned text, borders and the cell
/// rectangles, clipped where the row's exact height or a fixed table's column is too small for
/// the cell's text.
fn finish_table_rows(ctx: &mut Ctx, input: TableRows<'_>) -> TableLayout {
    let TableRows { story, table: t, path, depth, cell_text, rows, heights, bottoms, edges, floors, mut inners, leasts, x, total, before } = input;
    // Grid columns holding a vertical-merge continuation, per row.
    let cont: Vec<Vec<usize>> = t
        .rows
        .iter()
        .map(|r| {
            let mut gx = r.first_grid();
            r.cells
                .iter()
                .filter_map(|x| {
                    let g = gx;
                    gx += x.span();
                    (x.props.vmerge == VMerge::Continue).then_some(g)
                })
                .collect()
        })
        .collect();
    // Second pass: place cells with their row height, fills and borders.
    let mut out = Vec::with_capacity(rows.len());
    for (ri, cells) in rows.into_iter().enumerate() {
        let rh = heights.get(ri).copied().unwrap_or(0.0);
        let exact = t.rows.get(ri).is_some_and(|r| r.props.height_rule == HeightRule::Exact && r.props.height.is_some_and(|h| h > 0.0));
        let mut items = Vec::new();
        let mut parts = Vec::with_capacity(cells.len());
        for (ci, c) in cells.into_iter().enumerate() {
            let first = items.len();
            // A restart cell spans several rows: its height is their sum.
            let mut span_h = rh;
            if c.vmerge == VMerge::Restart {
                let mut k = ri + 1;
                while cont.get(k).is_some_and(|v| v.contains(&c.g)) {
                    span_h += heights.get(k).copied().unwrap_or(0.0);
                    k += 1;
                }
            }
            let rect = Rect::new(c.x, 0.0, c.w, span_h);
            if c.vmerge != VMerge::Continue
                && let Some(f) = c.fill
            {
                items.push(Placed::Fill { rect, color: f });
            }
            // Its background picture, over the shading and under the text, cut off at its edges.
            if c.vmerge != VMerge::Continue
                && let Some(pic) = t.rows.get(ri).and_then(|r| r.cells.get(ci)).and_then(|cell| cell.props.picture.as_deref())
            {
                let images = cell_picture(pic, rect, story, path);
                if !images.is_empty() {
                    items.push(Placed::Clip { rect, spin: wordcraft_geom::Spin::default(), items: images });
                }
            }
            // Behind-text frames count towards vertical alignment even without inline content.
            // They do not increase the row's flow height.
            let align_h = c
                .items
                .iter()
                .filter_map(|item| match item {
                    Placed::Object { rect, wrap: wordcraft_doc::para::Wrap::BehindText, .. } => Some(rect.bottom()),
                    _ => None,
                })
                .fold(c.h, f32::max);
            let mut dy = match c.valign {
                VAlign::Top => 0.0,
                VAlign::Center => ((span_h - align_h) / 2.0).max(0.0),
                VAlign::Bottom => (span_h - align_h).max(0.0),
            };
            // A middle or bottom cell as tall as its row moves nowhere, and still is lined up in
            // the part of a split row left on a page (see `align_in_part`).
            let aligned = c.valign != VAlign::Top && c.turned.is_none();
            let end = (c.vmerge != VMerge::Continue && c.turned.is_none()).then_some(c.end + dy);
            let mut cell_items = c.items;
            if let Some(tn) = c.turned {
                dy = 0.0;
                let m = c.margins;
                // The lines run the cell's whole height (laid out again if the row grew).
                let len = (span_h - (c.h - tn.len)).clamp(4.0, TURNED_LIMIT);
                let mut across = tn.across;
                if (len - tn.len).abs() > 0.01
                    && let Some(cell) = t.rows.get(ri).and_then(|r| r.cells.get(tn.ci))
                {
                    let mut cpath = path.to_vec();
                    cpath.extend([ri as u32, tn.ci as u32]);
                    let text = cell_text.iter().find(|(r, _)| *r == tn.region).map(|(_, c)| c);
                    // Same list numbers as the first layout: lay it out from the same counters.
                    let now = (std::mem::replace(&mut ctx.counters, tn.snap.0), std::mem::replace(&mut ctx.eq_count, tn.snap.1));
                    let around = beside_cell(ctx.doc, t, (ri, tn.ci), before);
                    let b = layout_box(ctx, BoxInput { around, ..BoxInput::cell(story, &cell.blocks, &cpath, len, text, depth) });
                    (cell_items, across) = (b.items, b.height.max(b.floats_bottom));
                    (ctx.counters, ctx.eq_count) = now;
                }
                // Lines stack across the cell from its start edge (right for top-to-bottom text,
                // left for bottom-to-top); the vertical alignment moves them across it.
                let cw = (c.w - m[1] - m[3]).max(0.0);
                let off = match c.valign {
                    VAlign::Top => 0.0,
                    VAlign::Center => ((cw - across) / 2.0).max(0.0),
                    VAlign::Bottom => (cw - across).max(0.0),
                };
                let (ox, oy) = match tn.turn {
                    TextDirection::Up => (c.x + m[1] + off, tn.top + len),
                    _ => (c.x + m[1] + cw - off, tn.top),
                };
                for it in &mut cell_items {
                    it.turn(tn.turn, ox, oy);
                }
            }
            let content = items.len();
            for mut it in cell_items {
                it.translate(0.0, dy);
                items.push(it);
            }
            let content = content..items.len();
            let align = (dy > 0.0 || aligned).then_some(CellAlign { content: content.clone(), valign: c.valign, dy, height: align_h });
            let b = c.borders;
            let (x0, x1, y0, y1) = (c.x, c.x + c.w, 0.0, rh);
            // Horizontal edges run on over half of each visible vertical edge, so the corners
            // close the way Word draws them instead of leaving a notch at thick borders.
            let half = |o: Option<Border>| o.filter(Border::is_visible).map_or(0.0, |e| crate::display::rule_width(&e) / 2.0);
            let (hx0, hx1) = (x0 - half(b.left), x1 + half(b.right));
            let top_vis = c.vmerge != VMerge::Continue;
            if top_vis && let Some(e) = b.top.filter(Border::is_visible) {
                items.push(Placed::Rule { x0: hx0, y0, x1: hx1, y1: y0, border: e });
            }
            let last_of_merge = c.vmerge == VMerge::None || !cont.get(ri + 1).is_some_and(|v| v.contains(&c.g));
            if last_of_merge && let Some(e) = b.bottom.filter(Border::is_visible) {
                items.push(Placed::Rule { x0: hx0, y0: y1, x1: hx1, y1, border: e });
            }
            if let Some(e) = b.left.filter(Border::is_visible) {
                items.push(Placed::Rule { x0, y0, x1: x0, y1, border: e });
            }
            if let Some(e) = b.right.filter(Border::is_visible) {
                items.push(Placed::Rule { x0: x1, y0, x1, y1, border: e });
            }
            items.push(Placed::Cell {
                rect: Rect::new(c.x, 0.0, c.w, if c.vmerge == VMerge::Continue { rh } else { span_h }),
                covered: c.vmerge == VMerge::Continue,
                table: wordcraft_doc::Path(path.to_vec()),
                row: ri,
                cell: ci,
                story,
                // A fixed table's cell too narrow for any text (its lines are laid out 4 pt wide)
                // clips them, as Word does, rather than letting them run past its edges; so does a
                // cell whose text is set out of it (#6670).
                clip: (exact && c.h > span_h + 0.01)
                    || (t.props.fixed && c.w - c.margins[1] - c.margins[3] < 4.0)
                    || hangs_out(items.get(content.start..).unwrap_or_default(), (c.x, c.x + c.w)),
            });
            // On a continuation the cell opens with the border of a first row (see [`PageTop`]):
            // every cell of the row keeps clear of the widest of them.
            let top = c.margins[0] + c.open_band;
            let page_top = (c.vmerge != VMerge::Continue && !exact).then_some(PageTop { border: c.opening, x: (hx0, hx1), lift: c.lift, content });
            parts.push(CellPart { top, items: first..items.len(), end, align, page_top });
        }
        out.push(RowLayout {
            height: rh,
            items,
            bottom: bottoms.get(ri).copied().unwrap_or(0.0),
            edge: edges.get(ri).copied().unwrap_or(0.0),
            floor: floors.get(ri).copied().unwrap_or(0.0),
            cells: parts,
            inner: inners.get_mut(ri).map(std::mem::take).unwrap_or_default(),
            least: leasts.get(ri).copied().flatten(),
        });
    }
    TableLayout { x, width: total, rows: out }
}

/// Split a row at `cut` (points below the row's top) so the part above fits on this page.
/// Paragraph lines break between lines; fills, vertical rules and cell areas are cut; the
/// rest moves up to the top of the continuation. `None` when no line fits above the cut.
///
/// Like Word, the part left on the page keeps the cells' bottom margin and border below its
/// text and a cell's last paragraph its space after (a row only that much taller than the room
/// left splits rather than moving on whole), and widow control keeps two lines of a paragraph on
/// either side of the break. A cell aligned to the middle or bottom of the row is aligned within
/// the part left on the page when all its text fits there, and starts at the top of the cell
/// otherwise. Each cell's text goes on at the top of the continuation, and the
/// continuation is as tall as the cell needing the most room, and at least the rest of the row;
/// an at-least row's continuation grows to the row's least height where it is placed (see
/// [`grow_to_floor`]).
#[cfg(test)]
pub fn split_row(row: &RowLayout, cut: f32) -> Option<(RowLayout, RowLayout)> {
    split_row_with(row, cut, false, None, false, true)
}

/// [`split_row`] or [`split_row_keeping_cells`] (`whole_cells`) where the rows of the tables in
/// the row's cells are known: one of them that moves on whole opens the continuation with the
/// border in `tops`. This is the split the page flow places.
///
/// `under_headers`: the continuation goes under the table's repeated header rows. It keeps
/// clear of its opening border all the same, but the border drawn on that edge is the one the
/// row has in the table, under the header row's bottom border (measured in Word for Windows:
/// under a header row of a table with a 3 pt top border and 0.5 pt lines between its rows the
/// text that goes on starts 3 pt lower, and the line drawn there is the 0.5 pt one).
pub(crate) fn split_row_opening(row: &RowLayout, cut: f32, whole_cells: bool, tops: &RowTops, under_headers: bool) -> Option<(RowLayout, RowLayout)> {
    split_row_with(row, cut, whole_cells, Some(tops), under_headers, true)
}

/// [`split_row_opening`] that splits the rows of the tables in the row's cells wherever the cut
/// falls, also one that goes on whole (see [`inner_rows_going`]): for a row on a fresh page that
/// would keep nothing there otherwise.
pub(crate) fn split_row_through(row: &RowLayout, cut: f32, tops: &RowTops, under_headers: bool) -> Option<(RowLayout, RowLayout)> {
    split_row_with(row, cut, false, Some(tops), under_headers, false)
}

/// [`split_row`] for the first part of a row on a page that already holds something: `None`
/// also when a cell would be left empty on this page because its first line, starting above the
/// cut, runs below it (#4272). A line is never split, and an inline picture is one line, so a
/// cell holding only a picture taller than the room keeps nothing there; rather than leave the
/// other cells' text beside an empty cell, the row moves on whole (see `docs/layout-parity.md`,
/// Tables). So it does when what the cell starts with is a row of a table that goes on whole
/// (see [`inner_rows_going`]; measured in Word for Windows: beside a cell of long text, a cell
/// starting with a nested row of 300 pt takes the whole row on with 120 pt of room). Content of
/// a cell aligned below the cut doesn't count.
pub fn split_row_keeping_cells(row: &RowLayout, cut: f32) -> Option<(RowLayout, RowLayout)> {
    split_row_with(row, cut, true, None, false, true)
}

/// What of a cell's content goes on whole with a row of a table in it: everything of that table
/// from `top` down to `bottom`, its end, between `x0` and `x1`. Another table beside it in the
/// same cell has a region of its own, or none.
#[derive(Clone, Copy)]
struct Gone {
    top: f32,
    bottom: f32,
    x0: f32,
    x1: f32,
    /// A row of the same table stays above it: the border between them closes the table there.
    under_a_row: bool,
}

impl Gone {
    /// Whether a thing from `top` to `bottom`, `x` wide, is part of it (`slack` for a border,
    /// which runs on over the edges it meets).
    fn holds(&self, (top, bottom): (f32, f32), x: (f32, f32), slack: f32) -> bool {
        top >= self.top - 0.01 && bottom <= self.bottom + 0.26 && x.0 >= self.x0 - slack && x.1 <= self.x1 + slack
    }

    /// Whether `it`, an area, shading, border or picture, goes on whole with it, and if so
    /// whether it stays on the page as well: the border above the row that goes on, where that
    /// closes the table. A picture or shape goes with it when it lies within the region; one
    /// that reaches past its edges is placed like any other, by whether it fits on the page.
    fn takes(&self, it: &Placed, own_depth: Option<usize>) -> Option<bool> {
        match it {
            Placed::Fill { rect, .. }
            | Placed::Image { rect, .. }
            | Placed::Shape { rect, .. }
            | Placed::Graphic { rect, .. }
            | Placed::Clip { rect, .. }
            | Placed::Object { rect, .. } => self.holds((rect.y, rect.bottom()), (rect.x, rect.x + rect.w), 0.3).then_some(false),
            Placed::Cell { rect, table, .. } if Some(table.0.len()) > own_depth => {
                self.holds((rect.y, rect.bottom()), (rect.x, rect.x + rect.w), 0.3).then_some(false)
            }
            Placed::Rule { x0, y0, x1, y1, border } => {
                let (top, bottom) = (y0.min(*y1), y0.max(*y1));
                // integ: the border above the row is left to the opening borders of #6594, where a
                // row of the same table stays above it; a table's first row takes its top border on.
                let above = bottom - self.top < 0.01;
                (!(above && self.under_a_row) && self.holds((top, bottom), (x0.min(*x1), x0.max(*x1)), border.width.clamp(0.0, 12.0) + 0.5))
                    .then_some(false)
            }
            _ => None,
        }
    }

    /// Put `it` where it goes if it goes on whole with this (see [`Gone::takes`]): on the part
    /// that goes on (`b`), `shift` higher, and on the part left (`a`) too when it stays as well.
    fn place(&self, it: &Placed, own_depth: Option<usize>, shift: f32, a: &mut Vec<Placed>, b: &mut Vec<Placed>) -> bool {
        let Some(stays) = self.takes(it, own_depth) else { return false };
        if stays {
            a.push(it.clone());
        }
        let mut it = it.clone();
        it.translate(0.0, -shift);
        b.push(it);
        true
    }
}

/// The rows of the tables in the cells of `row` that go on whole when the part of `row` left on
/// the page is cut at `cut`, its text ending at `limit`, and what goes on with them in each cell:
/// the ones that start above the cut, don't fit above the limit with the border their table
/// closes with under them, and keep no part there. A row keeps a part when it may split (it is
/// neither marked "can't split" nor of an exact height, and an at-least row's least height fits)
/// and `splits`, the lines that stay by themselves, leaves it one: the last line of a cell needs
/// the cell's end on the page, and widow and orphan control has had its say there.
///
/// Measured in Word for Windows with one-line rows of 15 pt in a cell, the room moved in steps of
/// 0.1 pt: the third row stays from where the room is its bottom plus the nested table's bottom
/// border plus the outer row's bottom band, for automatic, at-least and exact rows alike; a row
/// of two lines keeps the first one from where that line and the borders fit; and a row of
/// 300 pt, exact or at least, with 120 pt of room goes on whole, with one line or with thirty.
/// A row's least height is the one Word lays it out with, the cell margins and borders on top of
/// the height asked for ([`RowLayout::least`]): a row of at least 60 pt with margins of 10 pt
/// and twelve lines goes on whole with 81 pt of room and splits with 83. With widow control a
/// paragraph of two lines takes its row on whole where only its first line fits, and one of
/// three where two do; without, those lines stay.
/// Each table in the row breaks where its own rows say: a row that goes on in one cell, or in one
/// of two tables side by side in a cell, takes nothing along in the other. None go on whole when
/// `whole` is off.
fn inner_rows_going<'a>(
    row: &'a RowLayout,
    cells: &CellItems<'_>,
    splits: &[Vec<usize>],
    own_depth: Option<usize>,
    (limit, cut): (f32, f32),
    whole: bool,
) -> (Vec<&'a InnerRow>, Vec<Vec<Gone>>) {
    let mut gone: Vec<Vec<Gone>> = vec![Vec::new(); cells.len()];
    if row.inner.is_empty() || !whole {
        return (Vec::new(), gone);
    }
    // Each row's cell of `row`, its top, where its shortest cell ends (a vertically merged cell
    // runs past its own row) and its sides, and whether any of its lines would stay.
    struct Band {
        cell: usize,
        top: f32,
        bottom: f32,
        x: (f32, f32),
        keeps: bool,
    }
    let mut bands: std::collections::BTreeMap<(&[u32], usize), Band> = std::collections::BTreeMap::new();
    // Where each table ends.
    let mut ends: std::collections::BTreeMap<&[u32], f32> = std::collections::BTreeMap::new();
    for (ci, items) in cells.iter().enumerate() {
        for it in items.iter() {
            let Placed::Cell { rect, table, row: r, .. } = it else { continue };
            if Some(table.0.len()) <= own_depth {
                continue;
            }
            let end = ends.entry(table.0.as_slice()).or_insert(f32::MIN);
            *end = end.max(rect.bottom());
            let band = bands.entry((table.0.as_slice(), *r)).or_insert(Band {
                cell: ci,
                top: rect.y,
                bottom: rect.bottom(),
                x: (rect.x, rect.x + rect.w),
                keeps: false,
            });
            (band.top, band.bottom) = (band.top.min(rect.y), band.bottom.min(rect.bottom()));
            band.x = (band.x.0.min(rect.x), band.x.1.max(rect.x + rect.w));
        }
    }
    // Text in a table in one of a row's cells is that row's text too.
    let depths: std::collections::BTreeSet<usize> = bands.keys().map(|k| k.0.len()).collect();
    for (it, &split) in cells.iter().zip(splits).flat_map(|(items, splits)| items.iter().zip(splits)) {
        let Placed::Lines { path, l0, .. } = it else { continue };
        for &d in depths.iter().filter(|_| split > *l0) {
            let (Some(table), Some(&r)) = (path.0.get(..d), path.0.get(d)) else { continue };
            if let Some(band) = usize::try_from(r).ok().and_then(|r| bands.get_mut(&(table, r))) {
                band.keeps = true;
            }
        }
    }
    let rows = inner_rows(row);
    let mut going = Vec::new();
    for n in &row.inner {
        let Some(band) = bands.get(&(n.table.as_slice(), n.row)) else { continue };
        // The rows its table is in keep their bottom band and closing border under it too, as
        // `part_splits` keeps them under its lines.
        let around: f32 = rows_holding(&rows, &n.table).iter().map(|m| (m.below + m.edge).max(0.0)).sum();
        let fits = |end: f32| end + n.edge.max(0.0) + around <= limit + 0.01;
        let keeps_part = !n.fixed && n.least.is_none_or(|h| fits(band.top + h)) && band.keeps;
        if band.top < cut && !fits(band.bottom) && !keeps_part {
            going.push(n);
            let (Some(regions), Some(&bottom)) = (gone.get_mut(band.cell), ends.get(n.table.as_slice())) else { continue };
            // One region a table: from the highest of its rows that go on.
            match regions.iter_mut().find(|g| (g.x0, g.x1, g.bottom) == (band.x.0, band.x.1, bottom)) {
                Some(g) if band.top < g.top => (g.top, g.under_a_row) = (band.top, n.row > 0),
                Some(_) => {}
                None => regions.push(Gone { top: band.top, bottom, x0: band.x.0, x1: band.x.1, under_a_row: n.row > 0 }),
            }
        }
    }
    (going, gone)
}

/// The top of each cell's text on this page, which decides the paragraph that starts the cell's
/// part of the page. Only text in the flow counts: a floating picture or shape anchored in the
/// cell can sit above it without the text being any less the first, and a cell's background
/// picture (a clip as big as one of `areas`) is no text.
fn cell_tops(cells: &CellItems<'_>, areas: &[Rect]) -> Vec<f32> {
    let content_top = |it: &Placed| -> Option<f32> {
        if matches!(it, Placed::Clip { rect, .. } if areas.contains(rect)) {
            return None;
        }
        if let Some((_, _, _, y)) = text_lines(it) {
            return Some(y);
        }
        it.turned_bounds().map(|r| r.y)
    };
    cells.iter().map(|items| items.iter().filter_map(content_top).fold(f32::MAX, f32::min)).collect()
}

/// The first line of each paragraph of the cells of `row` that moves on when the text of the
/// part left on the page ends at `limit` (`l1` when all of them stay), by cell and item.
///
/// A cell's last paragraph ends with the cell's content, its space after (see [`line_split`]).
/// A table in a cell is laid out the same way within it: its lines stay above the room its row
/// keeps below its text and the border its table closes with where the page ends (see
/// [`InnerRow`]), on top of the row's own bottom band, and the last paragraph of one of its
/// cells needs its space after there too. Measured in Word for Windows with 120 pt of room: of
/// two one-line paragraphs in a nested cell, the second with 280 pt after it, the first stays
/// and the second goes on; one paragraph with that space after it goes on with its row; and
/// with a bottom cell margin of 280 pt both lines do.
///
/// `tops`: where each cell's text starts on the page (see [`cell_tops`]), so that the topmost
/// paragraph splits as `line_split`'s `first` says; `None` where whole cells move on.
fn part_splits(row: &RowLayout, cells: &CellItems<'_>, ends: &[Option<f32>], limit: f32, tops: &[Option<f32>]) -> Vec<Vec<usize>> {
    let bottom = |it: &Placed| text_lines(it).and_then(|(p, l0, l1, y)| crate::item_bottom(y, p, l0, l1));
    let rows = inner_rows(row);
    cells
        .iter()
        .zip(ends)
        .zip(tops)
        .map(|((items, end), top)| {
            // Where the cell's text ends, and the text of each cell of the tables in it: the
            // paragraph ending lowest is a cell's last.
            let lowest = items.iter().filter_map(bottom).fold(f32::MIN, f32::max);
            let mut nested: std::collections::BTreeMap<(&[u32], usize, u32), f32> = std::collections::BTreeMap::new();
            for (it, b) in items.iter().filter_map(|it| Some((it, bottom(it)?))) {
                for key in rows_holding(&rows, lines_path(it)).into_iter().filter_map(|n| n.cell_of(lines_path(it))) {
                    let lowest = nested.entry(key).or_insert(f32::MIN);
                    *lowest = lowest.max(b);
                }
            }
            items
                .iter()
                .map(|it| {
                    let Some((para, l0, l1, y)) = text_lines(it) else { return 0 };
                    let last = |lowest: f32| bottom(it).filter(|b| l1 == para.lines.len() && *b >= lowest - 0.01);
                    let first = top.is_some_and(|top| y <= top + 0.01);
                    // The innermost row of a table in the cell that holds it.
                    let held = rows_holding(&rows, lines_path(it));
                    let Some(n) = held.last() else {
                        return line_split(para, (l0, l1), y, limit, end.filter(|_| last(lowest).is_some()), first);
                    };
                    // What the rows it is in keep below it, and where its own cell's content ends.
                    let below: f32 = held.iter().map(|n| (n.below + n.edge).max(0.0)).sum();
                    let end =
                        n.cell_of(lines_path(it)).and_then(|key| nested.get(&key)).and_then(|&lowest| last(lowest)).map(|b| b + para.rp.space_after);
                    line_split(para, (l0, l1), y, limit - below.min(limit.max(0.0)), end, first)
                })
                .collect()
        })
        .collect()
}

/// `splits` with none of the lines of the rows `going` on whole left on the page.
fn without_going(cells: &CellItems<'_>, mut splits: Vec<Vec<usize>>, going: &[&InnerRow]) -> Vec<Vec<usize>> {
    for (it, split) in cells.iter().zip(&mut splits).flat_map(|(items, splits)| items.iter().zip(splits)) {
        if let Placed::Lines { path, l0, .. } = it
            && going.iter().any(|n| n.holds(&path.0))
        {
            *split = *l0;
        }
    }
    splits
}

/// Whether widow/orphan control leaves a cell with nothing above `limit`, though its first line
/// would fit there. Such a cell takes the whole row on with it: Word doesn't leave the other
/// cells behind beside an empty one (observed with synthetic documents). Trailing space alone can
/// move the last paragraph without deferring the whole row.
fn widows_empty_a_cell(cells: &CellItems<'_>, splits: &[Vec<usize>], limit: f32) -> bool {
    let fits = |bottom: f32| bottom <= limit + 0.01;
    cells.iter().zip(splits).any(|(items, splits)| {
        let first = items.iter().zip(splits).find_map(|(it, &split)| text_lines(it).map(|t| (t, split)));
        first.is_some_and(|((para, l0, l1, y), split)| {
            split == l0
                && para.rp.widow_control
                && l1.saturating_sub(l0) > 1
                && crate::item_bottom(y, para, l0, l1).is_some_and(|bottom| !fits(bottom))
                && para.lines.get(l0).is_some_and(|l| fits(y + l.top - para.lines.get(l0).map_or(0.0, |f| f.top) + l.height))
        })
    })
}

fn split_row_with(
    row: &RowLayout,
    cut: f32,
    whole_cells: bool,
    tops: Option<&RowTops>,
    under_headers: bool,
    inner_whole: bool,
) -> Option<(RowLayout, RowLayout)> {
    // Also rejects a NaN cut.
    if !(cut > 0.0 && cut < row.height) {
        return None;
    }
    let limit = cut - row.bottom.clamp(0.0, cut);
    let fits = |bottom: f32| bottom <= limit + 0.01;
    // A cell's background picture (a clip as big as the cell's area): split with the area like
    // shading, not moved on like a picture in the text.
    let areas: Vec<Rect> =
        row.items.iter().filter_map(|it| if let Placed::Cell { rect, covered: false, .. } = it { Some(*rect) } else { None }).collect();
    let background = |it: &Placed| matches!(it, Placed::Clip { rect, .. } if areas.contains(rect));
    // Each cell's items: every item of a row is in one of its cells.
    let (mut cells, mut ends, realign) = cells_from_top(row, limit);
    // A nested table's cell is deeper than the row's own.
    let own_depth = row.items.iter().filter_map(|it| if let Placed::Cell { table, .. } = it { Some(table.0.len()) } else { None }).min();
    // The first line of each paragraph that moves on (`l1` when all of them stay), by cell and
    // item.
    // The top of what each cell holds on this page: a paragraph there starts the cell's part of
    // the page, so a row that doesn't start below other content has nowhere to move it to (see
    // `line_split`). Not where whole cells move on.
    let text_tops: Vec<Option<f32>> = cell_tops(&cells, &areas).into_iter().map(|top| (!whole_cells).then_some(top)).collect();
    let splits = part_splits(row, &cells, &ends, limit, &text_tops);
    // The rows of the tables in the cells that go on whole: none of their text stays, and
    // nothing of their tables under them (none when such rows split too).
    let (going, gone) = inner_rows_going(row, &cells, &splits, own_depth, (limit, cut), inner_whole);
    let splits = without_going(&cells, splits, &going);
    if widows_empty_a_cell(&cells, &splits, limit) {
        return None;
    }
    // Turned text moves as a whole, like a picture: it stays where it fits, unless its row goes on.
    let turned_stays = |it: &Placed, r: Rect| fits(r.bottom()) && !going.iter().any(|n| n.holds(lines_path(it)));
    let lowered = align_in_part(row, &mut cells, &splits, &realign, &mut ends, cut, &gone);
    // The top of the first thing that moves on in each cell: a row that goes on whole goes on
    // from its top.
    let mut moved: Vec<f32> = gone.iter().map(|g| g.iter().map(|g| g.top).fold(f32::MAX, f32::min)).collect();
    // Whether each cell keeps anything on this page, and whether a line or picture of it that
    // moves on starts above the cut but runs below it (its space after aside), or a row of a
    // table in it that goes on whole does.
    let mut kept_cells = vec![false; cells.len()];
    let mut cut_through: Vec<bool> = gone.iter().map(|g| g.iter().any(|g| g.top < limit - 0.01)).collect();
    for (((((items, splits), m), kept), through), gone) in
        cells.iter().zip(&splits).zip(&mut moved).zip(&mut kept_cells).zip(&mut cut_through).zip(&gone)
    {
        // What goes on whole with a row is no part of what the cell keeps or cuts.
        for (it, &split) in items.iter().zip(splits).filter(|(it, _)| !gone.iter().any(|g| g.takes(it, own_depth).is_some())) {
            if background(it) {
                continue;
            }
            let mut runs_over = |top: f32, bottom: f32| *through |= top < limit - 0.01 && bottom > limit + 0.01;
            let top = if let Some(r) = it.turned_bounds() {
                if turned_stays(it, r) {
                    *kept = true;
                    None
                } else {
                    runs_over(r.y, r.bottom());
                    Some(r.y)
                }
            } else {
                match it {
                    Placed::Lines { para, l0, l1, y, .. } => {
                        *kept |= split > *l0;
                        let base = para.lines.get(*l0).map(|l| l.top).unwrap_or(0.0);
                        (split < *l1).then(|| {
                            let Some(l) = para.lines.get(split) else { return *y };
                            runs_over(y + l.top - base, y + l.top - base + l.height);
                            y + l.top - base
                        })
                    }
                    Placed::Image { rect, .. } | Placed::Shape { rect, .. } | Placed::Graphic { rect, .. } | Placed::Clip { rect, .. } => {
                        if fits(rect.bottom()) {
                            *kept = true;
                            None
                        } else {
                            runs_over(rect.y, rect.bottom());
                            Some(rect.y)
                        }
                    }
                    // A nested table's cell the cut runs through goes on from the cut, so what is
                    // below the cut keeps its size and the text after it stays below it (a
                    // floating table's fixed-height row in an otherwise fitting cell splits the
                    // row there). A row that is just taller than its text (a minimum height)
                    // moves on whole, as in Word.
                    Placed::Cell { rect, table, .. } if Some(table.0.len()) > own_depth && rect.y < cut && rect.bottom() > cut + 0.01 => Some(cut),
                    _ => None,
                }
            };
            if let Some(top) = top {
                *m = m.min(top);
            }
        }
    }
    let kept_any = kept_cells.iter().any(|&k| k);
    let first_moved = moved.iter().copied().fold(f32::MAX, f32::min);
    if !kept_any || first_moved == f32::MAX {
        return None;
    }
    // A cell left with nothing here because its first line or picture runs below the cut.
    if whole_cells && kept_cells.iter().zip(&cut_through).any(|(&kept, &through)| !kept && through) {
        return None;
    }
    let opened = nested_openers(&cells, &splits, &mut moved, own_depth, tops);
    let first_moved = moved.iter().copied().fold(f32::MAX, f32::min);
    // Each cell resumes below its own top margin and border band.
    let shifts: Vec<f32> = moved.iter().zip(&row.cells).map(|(&m, c)| ((if m < f32::MAX { m } else { first_moved }) - c.top).max(0.0)).collect();
    // The continuation is as tall as the cell needing the most room (what it moves on and the
    // bottom margin, the rest of the row for turned text), and at least the rest of the row.
    // A cell lined up lower in the part left here goes on with as much as if it had not moved.
    let full = (row.height - shifts.iter().zip(&lowered).map(|(s, d)| s - d).fold(f32::MAX, f32::min)).max(4.0);
    let mut need = row.height - cut;
    for ((end, &m), &s) in ends.iter().zip(&moved).zip(&shifts) {
        if m < f32::MAX {
            need = need.max(end.map_or(row.height, |e| e + row.bottom) - s);
        }
    }
    let height = need.clamp(4.0, full);
    // What runs to the row's bottom (cell areas, shading, side borders) ends at the
    // continuation's.
    let rest = (row.height - height).max(0.0);
    let geo_shift = |bottom: f32, shift: f32| if bottom >= row.height - 0.01 { rest } else { shift };
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let mut parts = Vec::with_capacity(cells.len());
    for ((((((c, items), splits), &shift), end), opened), gone) in
        row.cells.iter().zip(&cells).zip(&splits).zip(&shifts).zip(&ends).zip(&opened).zip(&gone)
    {
        let start = b.len();
        for (it, &split) in items.iter().zip(splits) {
            // A background picture: the part above the cut stays, and the continuation's area
            // shows the rest of it, from the cut down. Not one of a row that goes on whole.
            if let Placed::Clip { rect, spin, items: pictures } = it
                && background(it)
                && gone.iter().all(|g| g.takes(it, own_depth).is_none())
            {
                let (above, below) = split_rect(*rect, cut, geo_shift(rect.bottom(), shift));
                a.extend(above.map(|rect| Placed::Clip { rect, spin: *spin, items: pictures.clone() }));
                b.extend(below.map(|r| {
                    let mut pictures = pictures.clone();
                    for p in &mut pictures {
                        p.translate(0.0, r.y - rect.y.max(cut));
                    }
                    Placed::Clip { rect: r, spin: *spin, items: pictures }
                }));
                continue;
            }
            if let Some(r) = it.turned_bounds() {
                let mut it = it.clone();
                if turned_stays(&it, r) {
                    a.push(it);
                } else {
                    it.translate(0.0, -shift);
                    b.push(it);
                }
                continue;
            }
            match it {
                // The areas, shading and borders of a row of a table in the cell that goes on
                // whole, and of the rows under it, go on with it; the border above them stays
                // here too, as the one the table closes with.
                _ if gone.iter().any(|g| g.place(it, own_depth, shift, &mut a, &mut b)) => {}
                Placed::Lines { story, path, para, l0, l1, x, y, turn } => {
                    let base = para.lines.get(*l0).map(|l| l.top).unwrap_or(0.0);
                    if split > *l0 {
                        a.push(Placed::Lines {
                            story: *story,
                            path: path.clone(),
                            para: para.clone(),
                            l0: *l0,
                            l1: split,
                            x: *x,
                            y: *y,
                            turn: *turn,
                        });
                    }
                    if split < *l1 {
                        let top = para.lines.get(split).map(|l| y + l.top - base).unwrap_or(*y);
                        b.push(Placed::Lines {
                            story: *story,
                            path: path.clone(),
                            para: para.clone(),
                            l0: split,
                            l1: *l1,
                            x: *x,
                            y: top - shift,
                            turn: *turn,
                        });
                    }
                }
                Placed::Image { rect, .. }
                | Placed::Shape { rect, .. }
                | Placed::Graphic { rect, .. }
                | Placed::Clip { rect, .. }
                | Placed::Object { rect, .. } => {
                    if fits(rect.bottom()) {
                        a.push(it.clone());
                    } else {
                        let mut it = it.clone();
                        it.translate(0.0, -shift);
                        b.push(it);
                    }
                }
                // Shading and cell areas: the part above the cut stays, the rest moves up with the
                // continuation (a nested table's cell below the cut moves whole).
                Placed::Fill { rect, color } => {
                    let (above, below) = split_rect(*rect, cut, geo_shift(rect.bottom(), shift));
                    a.extend(above.map(|rect| Placed::Fill { rect, color: *color }));
                    b.extend(below.map(|rect| Placed::Fill { rect, color: *color }));
                }
                Placed::Cell { rect, covered, table, row: r, cell, story, clip } => {
                    let (above, below) = split_rect(*rect, cut, geo_shift(rect.bottom(), shift));
                    let cell_at =
                        |rect| Placed::Cell { rect, covered: *covered, table: table.clone(), row: *r, cell: *cell, story: *story, clip: *clip };
                    a.extend(above.map(cell_at));
                    b.extend(below.map(cell_at));
                }
                Placed::Rule { .. } => {
                    let at = RuleCut {
                        cut,
                        height: row.height,
                        rest,
                        shift,
                        reopen: under_headers || c.page_top.is_none(),
                        edge: opened.as_ref().and_then(|o| o.edge),
                        opens: opened.as_ref().and_then(|o| o.opens),
                    };
                    split_rule(it, &at, &mut a, &mut b);
                }
            }
        }
        // The border a nested row opens the part that goes on with, under the cell's own.
        for &(x0, x1, below, border) in opened.iter().flat_map(|o| &o.rules) {
            b.push(Placed::Rule { x0, y0: c.top + below, x1, y1: c.top + below, border });
        }
        // The border the part that goes on opens with at the top of its page.
        let page_top = c.page_top.as_ref().map(|t| PageTop { border: t.border, x: t.x, lift: 0.0, content: 0..0 });
        if let Some(PageTop { border: Some(border), x, .. }) =
            page_top.as_ref().filter(|t| !under_headers && t.border.is_some_and(|e| e.is_visible()))
        {
            b.push(Placed::Rule { x0: x.0, y0: 0.0, x1: x.1, y1: 0.0, border: *border });
        }
        parts.push(CellPart { top: c.top, items: start..b.len(), end: end.map(|e| e - shift), align: None, page_top });
    }
    // The part left on the page is placed and never split again.
    Some((
        RowLayout { height: cut, items: a, bottom: row.bottom, edge: 0.0, floor: 0.0, cells: Vec::new(), inner: Vec::new(), least: None },
        RowLayout { height, items: b, bottom: row.bottom, edge: row.edge, floor: row.floor, cells: parts, inner: row.inner.clone(), least: None },
    ))
}

/// Grow `row`, the part of an at-least row that goes on from the page before, to the row's least
/// height, as far as the `room` on its page allows.
///
/// Measured in Word for Windows: every part of such a row is at least as tall as the row's
/// height says, the cells' margins and the bands of the table's top border and the last row's
/// bottom border on top, and a part that tall would not fit on the page ends at the page's
/// bottom. The text that goes on stays at the top of the part, also in cells aligned to the
/// middle or bottom; the cells' areas, shading and borders that run to the part's bottom follow
/// it down.
pub fn grow_to_floor(row: &mut RowLayout, room: f32) {
    let height = row.floor.min(room);
    // `min` returns the other side of a NaN, so both are checked.
    if !(row.height > 0.0 && row.floor.is_finite() && !room.is_nan() && height > row.height + 0.01) {
        return;
    }
    let (old, grow) = (row.height, height - row.height);
    let to_bottom = |y: f32| y >= old - 0.01;
    // Only the row's own cells grow: their areas, their shading (as big as an area) and their
    // borders (across a whole cell or along its side). A table, or a shaded or bordered paragraph,
    // that ends at the part's bottom keeps its height.
    let depth = row.items.iter().filter_map(|it| if let Placed::Cell { table, .. } = it { Some(table.0.len()) } else { None }).min();
    let own: Vec<Rect> = row
        .items
        .iter()
        .filter_map(|it| match it {
            Placed::Cell { rect, table, .. } if Some(table.0.len()) == depth => Some(*rect),
            _ => None,
        })
        .collect();
    let across = |a: f32, b: f32| own.iter().any(|r| a.min(b) <= r.x + 0.01 && a.max(b) >= r.right() - 0.01);
    let along = |x: f32| own.iter().any(|r| (x - r.x).abs() < 0.01 || (x - r.right()).abs() < 0.01);
    for it in &mut row.items {
        match it {
            Placed::Fill { rect, .. } | Placed::Cell { rect, .. } if rect.y <= 0.01 && to_bottom(rect.bottom()) && own.contains(rect) => {
                rect.h += grow;
            }
            Placed::Rule { x0, y0, x1, y1, .. } => {
                if (*y0 - *y1).abs() < 0.01 {
                    if to_bottom(*y0) && across(*x0, *x1) {
                        *y0 += grow;
                        *y1 += grow;
                    }
                } else if *y1 >= *y0 && to_bottom(*y1) && along(*x0) {
                    *y1 += grow;
                } else if *y0 > *y1 && to_bottom(*y0) && along(*x0) {
                    *y0 += grow;
                }
            }
            _ => {}
        }
    }
    row.height = height;
}

/// Where a border of a row being split goes (see [`split_rule`]).
struct RuleCut {
    cut: f32,
    /// The row's height.
    height: f32,
    /// How far up the continuation is for what runs to the row's bottom, and for the rest.
    rest: f32,
    shift: f32,
    /// The continuation repeats the row's top border (it opens with one of its own otherwise).
    reopen: bool,
    /// The top edge of a nested row that opens the continuation with the borders drawn on it.
    edge: Option<f32>,
    /// The top edge of a nested row that opens the continuation with its opening border instead.
    opens: Option<f32>,
}

/// The parts of border `it` of a row split at `at.cut`: for the part left on the page (`a`) and
/// for the continuation (`b`). Horizontal: the top edge stays, the bottom edge moves, and both
/// fragments close. Vertical: cut in two.
fn split_rule(it: &Placed, at: &RuleCut, a: &mut Vec<Placed>, b: &mut Vec<Placed>) {
    let Placed::Rule { x0, y0, x1, y1, border } = it else { return };
    let rule = |y0: f32, y1: f32| Placed::Rule { x0: *x0, y0, x1: *x1, y1, border: *border };
    if (y0 - y1).abs() >= 0.01 {
        let (t, bt) = (y0.min(*y1), y0.max(*y1));
        if t < at.cut {
            a.push(rule(t, bt.min(at.cut)));
        }
        if bt > at.cut {
            let shift = if bt >= at.height - 0.01 { at.rest } else { at.shift };
            b.push(rule((t - shift).max(0.0), bt - shift));
        }
    } else if *y0 <= 0.01 {
        a.push(it.clone());
        if at.reopen {
            b.push(rule(0.0, 0.0));
        }
    } else if *y0 >= at.height - 0.01 {
        a.push(rule(at.cut, at.cut));
        b.push(rule(y0 - at.rest, y1 - at.rest));
    } else if *y0 <= at.cut {
        a.push(it.clone());
        if at.edge.is_some_and(|top| (y0 - top).abs() < 0.01) {
            b.push(rule(y0 - at.shift, y1 - at.shift));
        }
    } else if !at.opens.is_some_and(|top| (y0 - top).abs() < 0.01) {
        b.push(rule(y0 - at.shift, y1 - at.shift));
    }
}

/// The top edge of the nested tables' rows that open the continuation of a split row.
struct NestedTop {
    /// Where the top edge of a row that moves on whole is in the split row, when the border it
    /// opens with isn't known: the borders drawn on that edge go on with it.
    edge: Option<f32>,
    /// Where it is when that border is known: `rules` draw it, and the borders drawn on that edge
    /// in its table don't go on.
    opens: Option<f32>,
    /// The borders they open with: from where to where, how far below the cell's own, and the
    /// border.
    rules: Vec<(f32, f32, f32, Border)>,
}

/// For each cell of a row being split, the nested tables' rows that open the part that goes on,
/// if any do: the rows the first thing of the cell to move on is in. `moved`, the top of that
/// first thing, becomes the top of what the continuation starts with.
///
/// Such a row opens the part as the outer row does, under the border it would have as its
/// table's first row (`tops`), its text clear of that one: a row that goes on itself (some of
/// its text stays, by `splits`) under its top margin and that border's band, and inside it a row
/// that moves on whole from its own top edge. Without `tops` the first keeps no room and the
/// second the edge it has in its table, border and band.
fn nested_openers(
    cells: &CellItems<'_>,
    splits: &[Vec<usize>],
    moved: &mut [f32],
    own_depth: Option<usize>,
    tops: Option<&RowTops>,
) -> Vec<Option<NestedTop>> {
    let mut opened: Vec<Option<NestedTop>> = Vec::with_capacity(cells.len());
    for ((items, splits), m) in cells.iter().zip(splits).zip(moved) {
        opened.push(None);
        if *m == f32::MAX {
            continue;
        }
        // The nested rows the first thing to move on is in, from the outermost in.
        let mut rows = nested_rows(items, splits, own_depth, *m);
        rows.sort_by_key(|r| r.table.len());
        // Tables side by side in the cells of a nested row: one shift can't open the part with
        // each of them, so it starts at the first thing to move on.
        if rows.windows(2).any(|w| matches!(w, [a, b] if a.table.len() == b.table.len() && a.table != b.table)) {
            continue;
        }
        let (mut room, mut top, mut edge, mut opens, mut rules) = (0.0f32, *m, None, None, Vec::new());
        for r in &rows {
            let known = tops.and_then(|t| t.get(&(r.story, r.table.to_vec(), r.row)));
            for &(ci, x0, x1) in &r.sides {
                if let Some(b) = known.and_then(|k| k.borders.get(ci).copied().flatten()).filter(Border::is_visible) {
                    rules.push((x0, x1, room, b));
                }
            }
            if r.whole {
                // It starts the part from its top edge; what is in it stays as it is.
                top = r.top - known.map_or(0.0, |k| k.lift);
                edge = known.is_none().then_some(r.top);
                opens = known.is_some().then_some(r.top);
                break;
            }
            room += known.map_or(0.0, |k| k.top);
        }
        if rows.is_empty() || !(top - room).is_finite() {
            continue;
        }
        *m = top - room;
        if let Some(o) = opened.last_mut() {
            *o = Some(NestedTop { edge, opens, rules });
        }
    }
    opened
}

/// A row of a table inside a cell of a row being split.
struct NestedRow<'a> {
    story: StoryRef,
    table: &'a [u32],
    row: usize,
    top: f32,
    bottom: f32,
    /// None of its text stays on this page.
    whole: bool,
    /// Its cells' numbers and sides.
    sides: Vec<(usize, f32, f32)>,
}

/// The rows of the tables inside a cell with `items` that `at` (below the row's top) is in;
/// `splits` says what stays of the cell.
fn nested_rows<'a>(items: &'a [Placed], splits: &[usize], own_depth: Option<usize>, at: f32) -> Vec<NestedRow<'a>> {
    let mut rows: Vec<NestedRow<'a>> = Vec::new();
    for it in items {
        let Placed::Cell { rect, table, row, cell, story, covered: false, .. } = it else { continue };
        if Some(table.0.len()) <= own_depth || !(rect.y <= at && rect.bottom() > at) {
            continue;
        }
        let of_cell = |path: &wordcraft_doc::Path| {
            path.0.get(..table.0.len()) == Some(table.0.as_slice())
                && path.0.get(table.0.len()) == u32::try_from(*row).ok().as_ref()
                && path.0.get(table.0.len() + 1) == u32::try_from(*cell).ok().as_ref()
        };
        let moves = items.iter().zip(splits).all(|(o, &split)| match o {
            Placed::Lines { story: own, path, l0, .. } => !(own == story && of_cell(path) && split > *l0),
            _ => true,
        });
        let side = (*cell, rect.x, rect.x + rect.w);
        match rows.iter_mut().find(|r| (r.story, r.table, r.row) == (*story, table.0.as_slice(), *row)) {
            Some(r) => {
                (r.top, r.bottom, r.whole) = (r.top.min(rect.y), r.bottom.max(rect.bottom()), r.whole && moves);
                r.sides.push(side);
            }
            None => rows.push(NestedRow {
                story: *story,
                table: &table.0,
                row: *row,
                top: rect.y,
                bottom: rect.bottom(),
                whole: moves,
                sides: vec![side],
            }),
        }
    }
    rows
}

/// `row` as it stands at the top of a page the table doesn't start on: each cell opens with the
/// border of a first row (see [`PageTop`]) and its content keeps clear of that one, so the row
/// is as much taller or shorter as that border's band differs from the one the row has under
/// the row above.
///
/// `None` when the row stays as it is: a row with a cell covered by a vertical merge or of an
/// exact height, and one whose cells would move by different amounts.
pub fn at_page_top(row: &RowLayout) -> Option<RowLayout> {
    let lift = row.cells.first()?.page_top.as_ref()?.lift;
    let same = |c: &CellPart| c.page_top.as_ref().is_some_and(|t| (t.lift - lift).abs() < 0.01);
    // Also rejects NaN.
    if !(lift.abs() < 1000.0 && row.height + lift > 0.0 && row.cells.iter().all(same)) {
        return None;
    }
    let mut items = Vec::with_capacity(row.items.len() + row.cells.len());
    let mut cells = Vec::with_capacity(row.cells.len());
    for c in &row.cells {
        let top = c.page_top.as_ref()?;
        let first = items.len();
        let mut content = first..first;
        for i in c.items.clone() {
            let it = row.items.get(i)?;
            if top.content.contains(&i) {
                if i == top.content.start {
                    content.start = items.len();
                }
                let mut it = it.clone();
                it.translate(0.0, lift);
                items.push(it);
                content.end = items.len();
                continue;
            }
            // The cell's own area, shading and borders: they start at the row's top and run on
            // to its bottom, which moves.
            match it {
                // The border the cell has in the row: the opening one replaces it (below).
                Placed::Rule { y0, y1, .. } if (y0 - y1).abs() < 0.01 && *y0 <= 0.01 => {}
                Placed::Rule { x0, y0, x1, y1, border } if (y0 - y1).abs() >= 0.01 => {
                    items.push(Placed::Rule { x0: *x0, y0: y0.min(*y1), x1: *x1, y1: y0.max(*y1) + lift, border: *border });
                }
                Placed::Fill { rect, color } => {
                    items.push(Placed::Fill { rect: Rect::new(rect.x, rect.y, rect.w, (rect.h + lift).max(0.0)), color: *color })
                }
                Placed::Cell { .. } | Placed::Clip { .. } => {
                    let mut it = it.clone();
                    if let Placed::Cell { rect, .. } | Placed::Clip { rect, .. } = &mut it {
                        rect.h = (rect.h + lift).max(0.0);
                    }
                    items.push(it);
                }
                _ => {
                    let mut it = it.clone();
                    it.translate(0.0, lift);
                    items.push(it);
                }
            }
        }
        if let Some(border) = top.border.filter(Border::is_visible) {
            items.push(Placed::Rule { x0: top.x.0, y0: 0.0, x1: top.x.1, y1: 0.0, border });
        }
        cells.push(CellPart {
            top: c.top,
            items: first..items.len(),
            end: c.end.map(|e| e + lift),
            align: c.align.as_ref().map(|al| CellAlign { content: content.clone(), valign: al.valign, dy: al.dy, height: al.height + lift }),
            page_top: Some(PageTop { border: top.border, x: top.x, lift: 0.0, content }),
        });
    }
    Some(RowLayout { height: row.height + lift, items, bottom: row.bottom, edge: row.edge, floor: row.floor, cells, inner: row.inner.clone(), least: row.least.map(|h| h + lift) })
}

type CellItems<'a> = Vec<std::borrow::Cow<'a, [Placed]>>;

/// The items of each cell of a row being split, with each cell's content end, and the cells
/// aligned to the middle or bottom that fit above `limit`. Those cells go back to the top first:
/// Word runs such a cell from its top when its text doesn't all fit above the cut, and lines it
/// up within the part left on the page (in [`align_in_part`]) when it does.
fn cells_from_top(row: &RowLayout, limit: f32) -> (CellItems<'_>, Vec<Option<f32>>, Vec<Option<&CellAlign>>) {
    let mut ends = Vec::with_capacity(row.cells.len());
    let mut realign = Vec::with_capacity(row.cells.len());
    let cells = row
        .cells
        .iter()
        .map(|c| {
            let items = row.items.get(c.items.clone()).unwrap_or(&[]);
            let Some(al) = c.align.as_ref() else {
                ends.push(c.end);
                realign.push(None);
                return std::borrow::Cow::Borrowed(items);
            };
            let mut items = std::borrow::Cow::Borrowed(items);
            shift_content(&mut items, c, al, -al.dy);
            let end = c.end.map(|e| e - al.dy);
            ends.push(end);
            realign.push(end.is_some_and(|e| e <= limit + 0.01).then_some(al));
            items
        })
        .collect();
    (cells, ends, realign)
}

/// Line up the middle and bottom cells marked in `realign` within the part of the row left on the
/// page: as tall as the other cells' text kept there (by `splits`) and the bottom margin.
///
/// A middle or bottom cell whose text goes on to the next page is lined up in that part too, by
/// the text it keeps here. Measured in Word for Windows with a row cut after 17 lines: a cell
/// that keeps 15 of them (its paragraphs of three lines move on whole) starts one line down when
/// it is centred and two lines down when it is bottom-aligned, beside cells that keep all 17;
/// on the following pages every cell starts at the top. Returns how far each cell that goes on
/// was moved down here.
fn align_in_part(
    row: &RowLayout,
    cells: &mut [std::borrow::Cow<[Placed]>],
    splits: &[Vec<usize>],
    realign: &[Option<&CellAlign>],
    ends: &mut [Option<f32>],
    cut: f32,
    gone: &[Vec<Gone>],
) -> Vec<f32> {
    let mut lowered = vec![0.0; cells.len()];
    if row.cells.iter().all(|c| c.align.is_none()) {
        return lowered;
    }
    let limit = cut - row.bottom.clamp(0.0, cut);
    let mut kept = f32::MIN;
    // Where what each of those cells keeps on the page ends.
    let mut own = vec![f32::MIN; cells.len()];
    for (((((items, splits), _), end), own), gone) in
        cells.iter().zip(splits).zip(realign).zip(ends.iter()).zip(&mut own).zip(gone).filter(|((((_, al), _), _), _)| al.is_none())
    {
        // No further than the cell's content: its last paragraph may have dropped its space after.
        let stop = end.unwrap_or(f32::MAX);
        // integ (#6640 with #6580): what goes on whole with a row of a table is not kept here,
        // though its area or picture may end above the limit (its closing border does not fit).
        for (it, &split) in items.iter().zip(splits).filter(|(it, _)| !gone.iter().any(|g| g.takes(it, None).is_some())) {
            let bottom = match (it.turned_bounds(), it) {
                (Some(r), _) => Some(r.bottom()),
                // A hidden end-of-cell mark kept with its paragraph ends at the cell's content end.
                (None, Placed::Lines { para, l0, y, .. })
                    if split > *l0 && split == para.lines.len() && end.is_some_and(|e| hidden_mark(para, (*l0, split - 1), *y, e)) =>
                {
                    *end
                }
                // A paragraph kept whole ends with its space after.
                (None, Placed::Lines { para, l0, y, .. }) if split > *l0 => crate::item_bottom(*y, para, *l0, split)
                    .filter(|&b| b <= limit + 0.01)
                    .map(|b| if split == para.lines.len() { (b + para.rp.space_after).min(stop.max(b)).min(limit) } else { b }),
                (None, Placed::Image { rect, .. } | Placed::Shape { rect, .. } | Placed::Graphic { rect, .. } | Placed::Clip { rect, .. }) => {
                    Some(rect.bottom())
                }
                // A row of a table in the cell that stays: down to its bottom border, which is
                // below its text. The cell's own area runs to the row's bottom, past the limit.
                (None, Placed::Cell { rect, .. }) => Some(rect.bottom()),
                _ => None,
            };
            if let Some(b) = bottom.filter(|&b| b <= limit + 0.01) {
                kept = kept.max(b);
                *own = own.max(b);
            }
        }
    }
    // A cell aligned to the middle or bottom whose text all stays is text kept as well, and the
    // others line up against it too. Measured in Word for Windows: beside a centred cell of four
    // lines that stays whole and a top cell that keeps three, a centred cell of two lines starts
    // one line down, one of three half a line, and a bottom cell of one line three lines down.
    if kept > f32::MIN {
        kept = ends.iter().zip(realign).filter(|(_, al)| al.is_some()).filter_map(|(end, _)| *end).fold(kept, f32::max);
    }
    // The part of an at-least row is at least as tall as the row's height says (see
    // `grow_to_floor`), whatever room the page has under it, and its cells line up within that.
    // Measured in Word for Windows: a row of at least 12.75 pt that keeps one line of 9.2 pt has
    // it 1.8 pt down in a centred cell and 3.6 pt down in a bottom-aligned one, whether the
    // cell's text goes on or not; without a least height the same line stands at the top.
    if kept > f32::MIN {
        kept = kept.max((row.floor - row.bottom).min(limit));
    }
    let part = if kept > f32::MIN { kept + row.bottom } else { cut };
    for (((((items, al), c), end), own), lowered) in cells.iter_mut().zip(realign).zip(&row.cells).zip(ends).zip(own).zip(&mut lowered) {
        let Some(e) = *end else { continue };
        let dy = match (al, c.align.as_ref()) {
            (Some(al), _) => {
                let room = (part - al.height).max(0.0);
                let dy = if al.valign == VAlign::Center { room / 2.0 } else { room };
                dy.min((limit - e).max(0.0))
            }
            // Its text goes on: what it keeps here, against the tallest text kept.
            (None, Some(al)) if own > f32::MIN => {
                let room = (kept - own).max(0.0).min((limit - own).max(0.0));
                *lowered = if al.valign == VAlign::Center { room / 2.0 } else { room };
                *lowered
            }
            _ => continue,
        };
        let Some(al) = al.or(c.align.as_ref()) else { continue };
        shift_content(items, c, al, dy);
        *end = Some(e + dy);
    }
    lowered
}

/// Move the content of cell `c` (its items `items`) down by `dy`.
fn shift_content(items: &mut std::borrow::Cow<[Placed]>, c: &CellPart, al: &CellAlign, dy: f32) {
    for k in al.content.clone() {
        if let Some(it) = k.checked_sub(c.items.start).and_then(|k| items.to_mut().get_mut(k)) {
            it.translate(0.0, dy);
        }
    }
}

/// Where in the document the lines `it` are (nowhere for anything else).
fn lines_path(it: &Placed) -> &[u32] {
    if let Placed::Lines { path, .. } = it { &path.0 } else { &[] }
}

/// A cell paragraph's placed lines (not turned text): the paragraph, its lines `l0..l1` and the
/// top of line `l0`.
fn text_lines(it: &Placed) -> Option<(&ParaLayout, usize, usize, f32)> {
    match it {
        Placed::Lines { para, l0, l1, y, .. } if it.turned_bounds().is_none() => Some((para, *l0, *l1, *y)),
        _ => None,
    }
}

/// The first of lines `l0..l1` of `para` (placed with line `l0`'s top at `y`) that does not fit
/// above `limit`: the last line of a cell's last paragraph needs room down to the cell's content
/// `end`, its space after. Widow control keeps two lines on either side of the break, or moves
/// the paragraph on whole.
///
/// `first`: the paragraph is the topmost content of its cell on a page the row doesn't start
/// below other content on (the row continues from the page before, or starts the page). Moving
/// it whole would gain nothing, and Word then splits it where the lines fall (measured with
/// synthetic documents, Word for Windows 16.0, compatibility mode 15): a lone first line stays,
/// and a three-line paragraph with room for two splits two and one, not leaving the first line
/// alone (a continuation's lone line stays too). A paragraph of four lines or more still takes
/// one more line along with its widow.
/// Without this, nothing was kept and the row ran off the bottom of the page (#6823).
fn line_split(para: &ParaLayout, (l0, l1): (usize, usize), y: f32, limit: f32, end: Option<f32>, first: bool) -> usize {
    let n = para.lines.len();
    let mut k = l0;
    while k < l1 {
        let Some(bottom) = crate::item_bottom(y, para, l0, k + 1) else { break };
        let bottom = match end {
            Some(e) if hidden_mark(para, (l0, k), y, e) => e,
            Some(e) if k + 1 == n => e.max(bottom),
            _ => bottom,
        };
        if bottom > limit + 0.01 {
            break;
        }
        k += 1;
    }
    // The body's rule differs: there a widow takes a line along only when three or more lines are
    // on the page (`place_para_in_flow`).
    if para.rp.widow_control && k > l0 && k < l1 {
        // A widow: take one more line along, unless that leaves nothing of a paragraph that
        // starts the page on it, or its first line alone.
        if n - k == 1 {
            let taken = k - 1;
            if !(first && (taken <= l0 || (l0 == 0 && taken == 1))) {
                k = taken;
            }
        }
        // An orphan (the first line alone): the paragraph moves on whole.
        if l0 == 0 && k == 1 && !first {
            k = 0;
        }
    }
    k
}

/// Most copies of a tiled cell picture drawn.
const MAX_TILES: usize = 400;

/// A cell's background picture in `rect` (the cell's area): once at its own size where its
/// alignment puts it, tiled from the cell's top left, or stretched over the cell.
fn cell_picture(pic: &wordcraft_doc::props::CellPicture, rect: Rect, story: StoryRef, path: &[u32]) -> Vec<Placed> {
    use wordcraft_doc::props::PictureRepeat;
    let [w, h] = pic.size;
    let image = |r: Rect| Placed::Image {
        rect: r,
        media: pic.media.clone(),
        crop: [0.0; 4],
        story,
        path: wordcraft_doc::Path(path.to_vec()),
        off: usize::MAX,
        spin: wordcraft_geom::Spin::default(),
        fx: Default::default(),
    };
    let sized = w.is_finite() && h.is_finite() && w > 0.1 && h > 0.1;
    match pic.repeat {
        PictureRepeat::Stretch => vec![image(rect)],
        PictureRepeat::Tile if sized => {
            let (cols, rows) = ((rect.w / w).ceil().max(1.0), (rect.h / h).ceil().max(1.0));
            // Too many tiles to draw (or a cell of no finite size): one picture stretched over
            // the cell, as a page's picture is, so the cell is always covered.
            let tiles = cols * rows;
            if !tiles.is_finite() || tiles > MAX_TILES as f32 {
                return vec![image(rect)];
            }
            let (cols, rows) = (cols as usize, rows as usize);
            (0..rows)
                .flat_map(|r| (0..cols).map(move |c| (r, c)))
                .map(|(r, c)| image(Rect::new(rect.x + c as f32 * w, rect.y + r as f32 * h, w, h)))
                .collect()
        }
        _ if sized => {
            let at = |a: f32| if a.is_finite() { a.clamp(0.0, 1.0) } else { 0.0 };
            let x = rect.x + (rect.w - w) * at(pic.align[0]);
            let y = rect.y + (rect.h - h) * at(pic.align[1]);
            vec![image(Rect::new(x, y, w, h))]
        }
        _ => Vec::new(),
    }
}

/// Whether line `k` of `para` (placed with line `l0`'s top at `y`) is a hidden end-of-cell mark
/// alone on its line after a closing break: it starts at or below the cell's content `end`, so it
/// ends there, above it, and takes no room.
fn hidden_mark(para: &ParaLayout, (l0, k): (usize, usize), y: f32, end: f32) -> bool {
    crate::boxes::mark_alone(para, k) && para.lines.get(k).zip(para.lines.get(l0)).is_some_and(|(l, f)| y + l.top - f.top >= end - 0.01)
}

/// The parts of `r` above `cut` and below it, the latter moved up by `shift` (onto the
/// continuation of a row split at `cut`).
fn split_rect(r: Rect, cut: f32, shift: f32) -> (Option<Rect>, Option<Rect>) {
    let above = (r.y < cut).then(|| Rect::new(r.x, r.y, r.w, (r.bottom().min(cut) - r.y).max(0.0)));
    let top = (r.y - shift).max(0.0);
    let below = (r.bottom() > cut).then(|| Rect::new(r.x, top, r.w, (r.bottom() - shift - top).max(0.0)));
    (above, below)
}

/// A cell's table style parts.
type Region = PartSet;

/// The parts of the cell at grid column `g` spanning `span` of `ncols` columns in row `ri`.
fn region_of(t: &Table, style: Option<&TableStyleProps>, ri: usize, g: usize, span: usize, ncols: usize) -> Region {
    let rows = style.and_then(|s| s.parts.band_size).unwrap_or(0);
    let cols = style.and_then(|s| s.parts.col_band_size).unwrap_or(0);
    PartSet::of_cell(&t.props.look, (rows, cols), (ri, t.rows.len()), (g, span, ncols))
}

/// The table style's text formatting in `region`: each part's character formatting and paragraph
/// alignment over the last, lowest precedence first (ECMA-376 §17.7.6).
fn region_text(st: &TableStyleProps, region: Region) -> CellText {
    let mut chr = wordcraft_doc::CharProps::default();
    let mut para = st.para.clone();
    for part in region.iter() {
        let f = st.part(part);
        chr.overlay(&f.chr);
        if f.align.is_some() {
            para.align = f.align;
        }
    }
    CellText { para, chr }
}

/// Each column's narrowest and widest content, cell margins included: its longest word and its
/// longest line. A cell spanning columns shares what they lack between them; nested tables count
/// with their own. `None` when every cell is empty.
fn column_content(ctx: &mut Ctx, t: &Table, style: Option<&TableStyleProps>, depth: usize, grid: &[f32]) -> Option<Vec<(f32, f32)>> {
    let margins_def = default_margins(t, style);
    // The grid's width once: counting it walks every row.
    let ncols = grid_cols(t);
    let mut cols = vec![(0.0f32, 0.0f32); ncols.max(1)];
    let mut spanning = Vec::new();
    let mut any = false;
    let mut tborders = style.and_then(|s| s.parts.borders).unwrap_or_default();
    if let Some(own) = t.props.borders {
        tborders.overlay(&own);
    }
    for (ri, row) in t.rows.iter().enumerate() {
        let mut g = row.first_grid();
        for cell in &row.cells {
            let span = cell.span();
            if cell.props.vmerge != VMerge::Continue {
                let text = style.map(|st| region_text(st, region_of(t, style, ri, g, cell.span(), cols.len())));
                let (lo, hi) = blocks_content(ctx, &cell.blocks, text.as_ref(), depth);
                // A cell set not to wrap (`w:noWrap`) whose preferred width is not a fixed one, in
                // a table without fixed layout (a nested one is measured here too).
                let lo = if cell.props.no_wrap && cell.props.width.is_none() && !t.props.fixed { hi } else { lo };
                any |= hi > 0.0;
                let m = cell.props.resolved_margins(margins_def);
                let need = (lo + m[1] + m[3], hi + m[1] + m[3]);
                match cols.get_mut(g) {
                    Some(col) if span == 1 => *col = (col.0.max(need.0), col.1.max(need.1)),
                    _ => {
                        let edges = (g == row.first_grid(), g + span >= ncols.saturating_sub(row.grid_after()));
                        spanning.push((g, span, need, side_borders(cell, &tborders, edges)));
                    }
                }
            }
            g += span;
        }
        spanning.extend(row_gaps(row, g).map(|(g, span, w)| (g, span, (w, w), 0.0)));
    }
    for (g, span, need, borders) in spanning {
        let Some(cs) = cols.get_mut(g..g.saturating_add(span).min(ncols)) else { continue };
        let n = cs.len().max(1) as f32;
        let have_hi: f32 = cs.iter().map(|c| c.1).sum();
        let preferred = (!is_automatic(t)).then(|| grid.get(g..g + cs.len())).flatten();
        share_span_min(cs, preferred, need.0, borders);
        for c in cs {
            c.1 += (need.1 - have_hi).max(0.0) / n;
        }
    }
    any.then_some(cols)
}

// Share a span's extra minimum in preferred-column proportions. Each column keeps
// its own text minimum; automatic tables share the extra equally.
//
// A cell that fits its columns' preferred widths leaves them alone, as in Word: its minimum is
// shared so that no column needs more than its preferred width for it ([`share_fitting_span`]).
// `borders` is the room the cell's side borders take from it ([`side_borders`]). Measured in Word
// for Windows with a 300 pt table of 150, 100, 25 and 25 pt columns under a cell spanning them
// all: with a picture up to 300 pt wide in that cell the columns keep their widths, with one
// 300.5 pt wide the first three come out 144.2, 98.2 and 29.1 pt.
fn share_span_min(cols: &mut [(f32, f32)], grid: Option<&[f32]>, need: f32, borders: f32) {
    let extra = (need - cols.iter().map(|c| c.0).sum::<f32>()).max(0.0);
    let weight = |w: &f32| if w.is_finite() { w.clamp(0.0, UNBOUNDED) } else { 0.0 };
    let total = grid.map_or(0.0, |grid| grid.iter().take(cols.len()).map(weight).sum::<f32>());
    if total > 0.0 {
        if let Some(grid) = grid {
            if need + borders <= total + 0.01 {
                share_fitting_span(cols, grid, need);
                return;
            }
            for (c, w) in cols.iter_mut().zip(grid) {
                c.0 += extra * weight(w) / total;
            }
        }
        return;
    }
    let share = extra / cols.len().max(1) as f32;
    for c in cols {
        c.0 += share;
    }
}

// The minimum `need` of a cell that fits its columns' preferred widths `grid`, shared among them:
// a column that needs more for itself than its share by preferred width keeps that, and what
// is left of the cell's minimum goes to the other columns by their preferred widths. The
// columns then need the cell's minimum between them and no more (or what they need for
// themselves, when that is more), and none of them more than its preferred width unless its own
// content does. So a column with wide content of its own can still take room from the others:
// with a 300 pt picture over columns of 150, 100, 25 and 25 pt and a 50 pt picture in the third,
// the table stays 300 pt wide and the third column is 50 pt, as in Word (which takes the 25 pt
// from the second column alone; here every other column gives its share).
fn share_fitting_span(cols: &mut [(f32, f32)], grid: &[f32], need: f32) {
    let weight = |w: &f32| if w.is_finite() { w.clamp(0.0, UNBOUNDED) } else { 0.0 };
    let (mut rest, mut weights) = (need, grid.iter().take(cols.len()).map(weight).sum::<f32>());
    // Columns keeping their own minimum: each one leaves the others less to share, so more of
    // them may come to need more than their share.
    let mut own = vec![false; cols.len()];
    loop {
        let mut more = false;
        for ((c, w), own) in cols.iter().zip(grid).zip(own.iter_mut()) {
            if !*own && (weights <= 0.0 || c.0 > rest * weight(w) / weights) {
                *own = true;
                rest -= c.0;
                weights -= weight(w);
                more = true;
            }
        }
        if !more {
            break;
        }
    }
    for ((c, w), own) in cols.iter_mut().zip(grid).zip(&own) {
        if !own && weights > 0.0 {
            c.0 = c.0.max(rest * weight(w) / weights);
        }
    }
}

/// The grid columns row `row` leaves empty before its first cell and after its last one (which
/// ends at grid column `end`) when it gives their width (`w:wBefore`, `w:wAfter`): (first column,
/// columns, width in points). Column widths make room for them like for an empty cell.
fn row_gaps(row: &Row, end: usize) -> impl Iterator<Item = (usize, usize, f32)> {
    let p = &row.props;
    [(0, row.first_grid(), p.w_before), (end, row.grid_after(), p.w_after)]
        .into_iter()
        .filter(|&(_, n, _)| n > 0)
        .filter_map(|(g, n, w)| w.filter(|w| w.is_finite() && *w > 0.0).map(|w| (g, n, w.min(1584.0))))
}

/// The room a cell's left and right borders take from its width when Word decides whether the
/// cell fits its columns: half of each border, less a quarter of a point. `edges` tells whether
/// the cell is the first and the last of its row. Measured in Word for Windows with a picture in a
/// cell spanning a 300 pt table: with borders of 0.5, 1.5, 3 and 6 pt all round, the widest
/// picture that leaves the columns alone is 299.7, 298.7, 297.2 and 294.1 pt (the next ones tried,
/// 299.8, 298.9, 297.3 and 294.5 pt, move them).
fn side_borders(cell: &wordcraft_doc::Cell, table: &Borders, (first, last): (bool, bool)) -> f32 {
    let own = cell.props.borders.unwrap_or_default();
    let half = |b: Option<Border>| b.filter(Border::is_visible).map_or(0.0, |b| b.width.clamp(0.0, 12.0) / 2.0);
    let left = half(own.left.or(if first { table.left } else { table.inside_v }));
    let right = half(own.right.or(if last { table.right } else { table.inside_v }));
    (left + right - 0.25).max(0.0)
}

/// The narrowest and widest a block list can be laid out.
fn blocks_content(ctx: &mut Ctx, blocks: &Blocks, text: Option<&CellText>, depth: usize) -> (f32, f32) {
    let (mut lo, mut hi) = (0.0f32, 0.0f32);
    for b in blocks.iter() {
        let (l, h) = match &**b {
            Block::Para(p) => {
                let label = list_level(ctx, p).map(|l| (String::new(), l));
                ctx.para_measured(p, UNBOUNDED, text, label, para_content)
            }
            // A nested table: its fixed width, else its columns' but at least its preferred width
            // (its own, else its grid's when it has preferred widths at all). One whose width
            // comes from its columns is narrowed to the cell, as far as its columns' longest
            // words, and doesn't widen the cell before that; with room to spare it is as wide as
            // layout makes it: the widths its columns ask for (its cells', else its grid's), a
            // column narrower than its longest word as wide as the word, however long its text,
            // and what it takes beside its columns (its indent and the halves of its outer lines).
            Block::Table(nt) if depth < 8 => {
                let grid = if is_automatic(nt) { 0.0 } else { nt.grid.iter().filter(|w| w.is_finite()).map(|w| w.max(0.0)).sum() };
                let width = nt.props.width.filter(|w| w.is_finite()).unwrap_or(grid).clamp(0.0, UNBOUNDED);
                if nt.props.fixed && width > 0.0 {
                    (width, width)
                } else {
                    let style = table_style(ctx, nt);
                    // As `table_frame` decides it: a width of zero or less, or no number, is none.
                    let own_width = nt.props.width_pct.is_some_and(|p| p > 0.0) || nt.props.width.is_some_and(|w| w > 0.0);
                    let by_columns = !own_width && !nt.props.fixed && !no_cell_widths(nt);
                    let own = if by_columns { cell_widths(nt, grid_cols(nt).max(1)) } else { None };
                    let weights = own.unwrap_or_else(|| preferred_grid(nt, width));
                    let cols = column_content(ctx, nt, style.as_ref(), depth + 1, &weights).unwrap_or_default();
                    let (l, h) = cols.iter().fold((0.0, 0.0), |(l, h), c| (l + c.0, h + c.1));
                    if by_columns {
                        let out = outside(ctx, nt, default_margins(nt, style.as_ref()), &table_borders(nt, style.as_ref()));
                        let word = |i: usize| cols.get(i).map_or(0.0, |c: &(f32, f32)| if c.0.is_finite() { c.0 } else { 0.0 });
                        // Cells that give percentages share the grid's total out instead.
                        let shares = nt.rows.iter().any(|r| r.cells.iter().any(|c| c.props.width_pct.is_some()));
                        let wide = if shares { width.max(h) } else { weights.iter().enumerate().map(|(i, w)| w.max(word(i))).sum() };
                        ((l + out).max(0.0), (wide + out).max(0.0))
                    } else {
                        (width.max(l), width.max(h))
                    }
                }
            }
            Block::Table(_) => (0.0, 0.0),
        };
        lo = lo.max(l);
        hi = hi.max(h);
    }
    (lo, hi)
}

/// The list level `p` is in, for its indents (without counting it: measuring isn't laying out).
fn list_level(ctx: &Ctx, p: &Paragraph) -> Option<wordcraft_doc::numbering::Level> {
    let n = p.props.numbering.or_else(|| ctx.doc.styles.resolve_para(&p.props).numbering).filter(|n| n.num != 0)?;
    ctx.numbering.level(n.num, n.level).cloned()
}

/// A width to lay a paragraph out in so that only its own line breaks end lines.
const UNBOUNDED: f32 = 100_000.0;

/// A paragraph's longest word and longest line (between line breaks), indents included.
fn para_content(pl: &ParaLayout) -> (f32, f32) {
    let indents = pl.rp.indent_left.max(0.0) + pl.rp.indent_right.max(0.0) + pl.rp.indent_first.max(0.0);
    let (mut word, mut line, mut spaces) = (0.0f32, 0.0f32, 0.0f32);
    let (mut lo, mut hi) = (0.0f32, 0.0f32);
    for c in &pl.clusters {
        let adv = if c.adv.is_finite() { c.adv.clamp(0.0, UNBOUNDED) } else { 0.0 };
        match c.kind {
            ClKind::Space => {
                lo = lo.max(word);
                word = 0.0;
                spaces += adv;
            }
            ClKind::LineBreak | ClKind::PageBreak | ClKind::ColumnBreak => {
                lo = lo.max(word);
                hi = hi.max(line);
                (word, line, spaces) = (0.0, 0.0, 0.0);
            }
            _ => {
                word += adv;
                line += spaces + adv;
                spaces = 0.0;
                if c.break_after {
                    lo = lo.max(word);
                    word = 0.0;
                }
            }
        }
    }
    (lo.max(word) + indents, hi.max(line) + indents)
}

/// Whether text among a cell's `items` reaches out of the cell, whose edges are at `x0` and `x1`:
/// a line whose own edges lie outside them (a negative left, first-line or right indent larger
/// than the cell's margin), or whose text does (set at a tab stop past the cell). Word cuts such
/// text off at the cell's edges, with borders or without, in a first column and beside another
/// cell alike (measured in Word for Windows: a line of underscores set 21.3 pt out of its cell
/// to the left starts at the cell's edge, three of them and part of the fourth gone; a line that
/// a right indent of -40 pt lets run 34.6 pt past the cell ends at its edge; the first letter
/// of a numbered clause that the tab after its number takes to a stop past the cell is not
/// drawn; text set out by less than the cell's margin is whole).
fn hangs_out(items: &[Placed], (x0, x1): (f32, f32)) -> bool {
    let outside = |a: f32, b: f32| a < x0 - 0.01 || b > x1 + 0.01;
    items.iter().any(|it| match it {
        Placed::Lines { x: at, para, l0, l1, turn: TextDirection::Horizontal, .. } if !para.rp.bidi => {
            para.lines.get(*l0..*l1).is_some_and(|lines| {
                lines.iter().any(|l| outside(at + l.left, at + l.right) || text_reach(para, l).is_some_and(|(a, b)| outside(at + a, at + b)))
            })
        }
        _ => false,
    })
}

/// Where a line's text starts and where it ends, without the spaces after its last word (they
/// hang past the edge of any wrapped line). `None` for a line with nothing but spaces, and for
/// one in visual order, whose clusters are not where `xs` has them.
fn text_reach(para: &ParaLayout, l: &Line) -> Option<(f32, f32)> {
    if !l.vis.is_empty() {
        return None;
    }
    let last = (l.c0..l.c1).rev().find(|c| para.clusters.get(*c).is_some_and(|cl| cl.kind != ClKind::Space))?;
    Some((*l.xs.first()?, *l.xs.get(last + 1 - l.c0)?))
}

/// Whether nothing in `t` asks for a width (its own or any cell's): its columns then follow
/// their content alone.
fn is_automatic(t: &Table) -> bool {
    t.props.width.is_none()
        && t.props.width_pct.is_none()
        && t.rows.iter().all(|r| r.cells.iter().all(|c| c.props.width.is_none() && c.props.width_pct.is_none()))
}

/// How far past 100% cell percentages add up before they are more than the table: a fiftieth of
/// a percent is the least a file can say, and sums of rounded shares fall short of that.
const MORE_THAN_THE_TABLE: f32 = 0.005;

/// Consistent cell widths replace a stale grid without changing the table's total width.
/// Conflicting widths, spans and mixed points and percentages need the full shared-grid
/// algorithm.
fn apply_cell_widths(t: &Table, grid: &mut [f32]) {
    let Some(first) = t.rows.first() else { return };
    if first.cells.len() != grid.len() {
        return;
    }
    let widths: Option<Vec<f32>> = first.cells.iter().map(|c| c.props.width.filter(|w| w.is_finite() && *w > 0.0)).collect();
    let Some(widths) = widths else { return };
    let total: f32 = widths.iter().sum();
    if !total.is_finite() || (total - grid.iter().sum::<f32>()).abs() > 0.01 {
        return;
    }
    if t.rows.iter().any(|r| {
        r.cells.len() != grid.len()
            || r.cells.iter().zip(&widths).any(|(c, w)| c.span() != 1 || c.props.width_pct.is_some() || c.props.width != Some(*w))
    }) {
        return;
    }
    grid.copy_from_slice(&widths);
}

/// The room a visible border takes across a table row: [`Border::band`] of its width, which is
/// read up to 12 pt.
fn border_band(b: &Border) -> f32 {
    if b.is_visible() { Border { width: b.width.clamp(0.0, 12.0), ..*b }.band() } else { 0.0 }
}

/// Whether no cell of `t` asks for a width: Word then sizes the columns by their content and
/// ignores the grid, whatever the table's own width (generators write a placeholder grid).
fn no_cell_widths(t: &Table) -> bool {
    t.rows.iter().all(|r| r.cells.iter().all(|c| c.props.width.is_none() && c.props.width_pct.is_none()))
}

/// Word sizes each column by the percentage its cells ask for, whichever rows ask: cells without a
/// preferred width take no part, so a header row of percentages sizes the automatic rows below it.
/// The percentages are shares of the table's width, scaled up when they come short of 100%; past
/// 100% the columns take their shares left to right until the width runs out
/// (`overfull_shares`). A table without a
/// width of its own takes `avail` when autofit and its grid's width when fixed. Where rows ask
/// different percentages of a column it takes the largest. A merged cell's percentage is shared
/// by the columns under it that ask none of their own, in their grid proportions (Word shares it
/// by their content), and makes no column narrower than it asks. Measured in Word. Columns no cell
/// sizes and absolute widths keep the grid. Shares of no more than the table are whole twentieths
/// of a point (`whole_twentieths`), whatever the grid says; `table_frame` shares a table's own
/// width out again once the grid has it.
fn apply_pct_widths(t: &Table, grid: &mut [f32], avail: f32) {
    let Some(pcts) = pct_columns(t, grid) else { return };
    let sum: f32 = pcts.iter().sum();
    let own_width = t.props.width_pct.is_some_and(|p| p > 0.0) || t.props.width.is_some_and(|w| w > 0.0);
    // A table with its own width is scaled to it afterwards and `table_frame` shares that out
    // again; any positive total will do here. A fixed table without one keeps its grid's width.
    let total = if own_width || t.props.fixed { grid.iter().sum() } else { avail };
    if !sum.is_finite() || sum <= 0.0 || !total.is_finite() || total <= 0.0 {
        return;
    }
    if sum <= 100.0 + MORE_THAN_THE_TABLE {
        let shares = whole_twentieths(&pcts, sum, total);
        if own_width && shares.iter().any(|w| *w <= 0.0) {
            // A grid of next to nothing rounds to columns of nothing, which `table_frame` could
            // not share the table's own width out by: they keep their proportions until then.
            grid.iter_mut().zip(&pcts).for_each(|(w, p)| *w = total * p / sum);
        } else {
            grid.copy_from_slice(&shares);
        }
        return;
    }
    // A grid too narrow for the floor in every column shares its width out instead, so the table
    // keeps it.
    let floor = if t.props.fixed { FIXED_PCT_MIN_COLUMN.min(total / pcts.len() as f32) } else { 0.0 };
    grid.copy_from_slice(&overfull_shares(&pcts, total, floor));
}

/// The percentage each column of `t` asks for (see [`apply_pct_widths`]): the largest its cells
/// give, a merged cell's shared out by `grid`'s proportions. `None` where a cell gives a width in
/// points or a share that is no positive number, or a column is left without one.
fn pct_columns(t: &Table, grid: &[f32]) -> Option<Vec<f32>> {
    let mut pcts: Vec<Option<f32>> = vec![None; grid.len()];
    let mut merged: Vec<(usize, usize, f32)> = Vec::new();
    for row in &t.rows {
        let mut g = row.first_grid();
        for cell in &row.cells {
            if cell.props.width.is_some() {
                return None;
            }
            if let Some(p) = cell.props.width_pct {
                if !p.is_finite() || p <= 0.0 {
                    return None;
                }
                if cell.span() == 1 {
                    let slot = pcts.get_mut(g)?;
                    *slot = Some(slot.map_or(p, |q| q.max(p)));
                } else {
                    merged.push((g, cell.span(), p));
                }
            }
            g = g.saturating_add(cell.span());
        }
    }
    for (g, span, p) in merged {
        let cols = pcts.get_mut(g..g.saturating_add(span))?;
        let weights = grid.get(g..g.saturating_add(span))?;
        let own: f32 = cols.iter().flatten().sum();
        let free: f32 = cols.iter().zip(weights).filter(|(c, _)| c.is_none()).map(|(_, w)| *w).sum();
        let rest = (p - own).max(0.0);
        if free > 0.0 {
            for (c, w) in cols.iter_mut().zip(weights) {
                if c.is_none() {
                    *c = Some(rest * w / free);
                }
            }
        } else if own > 0.0 && rest > 0.0 {
            // Every column asks its own, short of the merged cell's: they grow to it together.
            cols.iter_mut().flatten().for_each(|c| *c *= p / own);
        }
    }
    let pcts = pcts.into_iter().collect::<Option<Vec<f32>>>()?;
    pcts.iter().all(|p| *p > 0.0).then_some(pcts)
}

/// Columns of `total` points sharing it by `pcts` (of `sum` together, 100 or less), in whole
/// twentieths of a point as Word keeps them: every column but the first is its share to the
/// nearest twentieth, halves up, and the first takes what the others leave. The grid in the file
/// plays no part, however near the shares it is.
///
/// Measured in Word for Windows 16.0.20625 by which of two lines of text 0.05 of a twentieth of a
/// point apart still fits a cell, in tables 9905 twentieths wide: under cells of 48 and 52% the
/// second cell is 5151 whether the grid says 5150, 5151, 5152, 5153 or 5154 for it or halves the
/// table, with fixed layout too (5150.6 exactly); 30.40, 30.42 and 39.18% give 3011, 3013 and
/// 3881; 33.34, 33.34 and 33.32% give 3303, 3302 and 3300; 25, 25 and 25% give 3301, 3302 and
/// 3302. With the columns of an eight-column form it gives the grid Word wrote for them to the
/// twentieth.
fn whole_twentieths(pcts: &[f32], sum: f32, total: f32) -> Vec<f32> {
    // Whole twentieths, halves up (the sliver keeps a half that arithmetic left just short of one).
    let twips = |w: f64| (w + 0.5 + 1e-6).floor();
    let table = twips(f64::from(total) * 20.0);
    // The shares in fiftieths of a percent, whole numbers as a file has them, so that a column of
    // exactly half a twentieth more is told from one just short of it.
    let fiftieths: Vec<f64> = pcts.iter().map(|p| f64::from(*p) * 50.0).map(|f| if (f - f.round()).abs() < 1e-3 { f.round() } else { f }).collect();
    let whole = if sum > 0.0 { fiftieths.iter().sum::<f64>() } else { 1.0 };
    let mut widths: Vec<f64> = fiftieths.iter().map(|f| twips(table * f / whole)).collect();
    if let Some((first, others)) = widths.split_first_mut() {
        *first = (table - others.iter().sum::<f64>()).max(0.0);
    }
    widths.iter().map(|w| (w / 20.0) as f32).collect()
}

/// Over 100%, as Word lays it out: the columns take their shares left to right until the table's
/// width runs out; the column it runs out in takes what is left, and those after it nothing. In an
/// autofit table autofit then widens them to their longest words at the others' expense. In a
/// fixed table they keep `floor` each, their text clipped, and the shares are of what is left
/// once those are set aside.
fn overfull_shares(pcts: &[f32], total: f32, floor: f32) -> Vec<f32> {
    let mut starved = 0;
    loop {
        let room = (total - floor * starved as f32).max(0.0);
        let mut used = 0.0;
        let mut short = 0;
        let widths: Vec<f32> = pcts
            .iter()
            .map(|p| {
                let w = (room * p / 100.0).min(room - used);
                if w < floor || w <= 0.0 {
                    short += 1;
                    return floor;
                }
                used += w;
                w
            })
            .collect();
        // More columns starved than were set aside for: set aside for them and share again.
        if short <= starved || starved >= pcts.len() {
            return widths;
        }
        starved = short;
    }
}

/// The narrowest a fixed table's columns get when the percentages before them fill the table
/// (measured in Word: 2 pt, with or without a table width).
const FIXED_PCT_MIN_COLUMN: f32 = 2.0;

/// The 4 pt a nearly empty column is given at least comes out of the other columns, in
/// proportion to what each has above it, so the table keeps `room` (its own width).
fn floors_within(grid: &mut [f32], room: f32) {
    let over = grid.iter().sum::<f32>() - room;
    let spare: f32 = grid.iter().map(|w| (w - 4.0).max(0.0)).sum();
    if over > 0.01 && spare + 0.01 >= over {
        let k = (over / spare).min(1.0);
        grid.iter_mut().for_each(|w| *w -= (*w - 4.0).max(0.0) * k);
    }
}

/// Word's autofit for a table whose widths may follow its content (`tblLayout` not fixed).
/// - With no cell asking for a width the columns come from their content alone, into `room`
///   (the table's own width, `target`, else the text area): each its widest line if they fit,
///   else shared out between narrowest and widest in proportion to how much each can give. A
///   table with a width of its own and room to spare is stretched to it, every column in
///   proportion to its widest line (measured on Word: 102.8, 217.0 and 131.5 pt laid out, 102.7,
///   216.7 and 131.5 drawn). Without a width of its own the table stays as narrow as its content.
/// - A table whose width comes from its columns (`preferred`, see `table_frame`) keeps them
///   while they fit `avail`, its room: a column narrower than its longest word grows to it, and
///   the table with it (measured on Word: cells of 50 and 250 pt, the first holding an 85 pt
///   word, come out 95.78 and 250.01 pt wide). Wider than the room (a template library writes
///   cells of 6000 and 24000 twips on an A4 page) the table is squeezed the way Word does it:
///   every column gets its longest word, and the room left is shared in proportion to how far
///   each preferred width exceeds that, so a column of short labels keeps most of its lines
///   whole while one of running text wraps. (Measured against Word: 116 pt predicted, 116 pt
///   drawn; 94.35 and 387.05 predicted, 94.34 and 387.20 drawn.)
/// - Otherwise (a table with a width of its own) the grid stands, but no column is narrower
///   than its longest word: the columns with room to spare give up the difference.
fn autofit(grid: &mut [f32], content: &[(f32, f32)], t: &Table, avail: f32, preferred: Option<&[f32]>, target: Option<f32>) {
    if grid.len() != content.len() || !avail.is_finite() {
        return;
    }
    let target = target.filter(|w| w.is_finite() && *w > 0.0);
    if no_cell_widths(t) {
        let room = target.unwrap_or(avail);
        let (lo, hi) = content.iter().fold((0.0f32, 0.0f32), |(l, h), c| (l + c.0, h + c.1.max(c.0)));
        if hi <= room {
            let stretch = if target.is_some() && hi > 0.01 { room / hi } else { 1.0 };
            for (w, c) in grid.iter_mut().zip(content) {
                *w = (c.1.max(c.0) * stretch).max(4.0);
            }
            if target.is_some() {
                floors_within(grid, room);
            }
            return;
        }
        let k = if lo >= room || hi - lo < 0.01 { 0.0 } else { (room - lo) / (hi - lo) };
        for (w, c) in grid.iter_mut().zip(content) {
            *w = (c.0 + (c.1.max(c.0) - c.0) * k).max(4.0);
        }
        return;
    }
    if let Some(pref) = preferred.filter(|p| p.len() == grid.len()) {
        // No column under 4 pt, unless it is given narrower: Word saves slivers of half a point
        // beside a ragged edge and keeps them.
        let floor = |p: &f32| if p.is_finite() { p.clamp(0.0, 4.0) } else { 4.0 };
        let mins: Vec<f32> = content.iter().zip(pref).map(|(c, p)| if c.0.is_finite() { c.0.max(floor(p)) } else { floor(p) }).collect();
        let lo: f32 = mins.iter().sum();
        let room = (avail - lo).max(0.0);
        let give: Vec<f32> = pref.iter().zip(&mins).map(|(p, m)| if p.is_finite() { (p - m).max(0.0) } else { 0.0 }).collect();
        let total_give: f32 = give.iter().sum();
        // While they fit, the preferred widths stand and a column narrower than its longest word
        // grows to it, the table with it.
        let k = if total_give > 0.01 { (room / total_give).min(1.0) } else { 0.0 };
        for ((w, m), g) in grid.iter_mut().zip(&mins).zip(&give) {
            *w = m + g * k;
        }
        return;
    }
    let short: f32 = grid.iter().zip(content).map(|(w, c)| (c.0 - *w).max(0.0)).sum();
    if short < 0.01 {
        return;
    }
    // Donors give equal widths until they reach their own content minimum.
    let mut rooms: Vec<_> = grid.iter().zip(content).map(|(w, c)| *w - c.0).filter(|room| *room > 0.0).collect();
    rooms.sort_by(f32::total_cmp);
    let mut remaining = short;
    let mut share = 0.0;
    for (i, room) in rooms.iter().enumerate() {
        share = remaining / (rooms.len() - i) as f32;
        if share <= *room {
            break;
        }
        remaining -= room;
    }
    for (w, c) in grid.iter_mut().zip(content) {
        *w = if *w < c.0 { c.0 } else { *w - (*w - c.0).min(share) };
    }
}

#[cfg(test)]
mod width_tests {
    use super::*;

    #[test]
    fn autofit_shares_donor_loss() {
        crate::test_fonts();
        let table = Table::new(1, 4, 260.0);
        let mut grid = [30.0, 120.0, 20.0, 90.0];
        let content = [(28.0, 28.0), (40.0, 120.0), (40.0, 40.0), (30.0, 90.0)];
        autofit(&mut grid, &content, &table, 260.0, None, None);
        assert_eq!(grid, [28.0, 111.0, 40.0, 81.0]);
    }

    /// #5074 review and #6575: the cells' percentages give the columns in whole twentieths of a
    /// point, every column but the first rounded and the first taking the rest, whatever the grid
    /// says, near the shares or not. Word for Windows, by which of two lines of text 0.05 of a
    /// twentieth apart still fits: under cells of 48 and 52% of a table 9905 twentieths wide the
    /// second cell is 5151 whether the grid says 5150, 5151, 5152, 5153 or 5154 for it.
    #[test]
    fn percentages_give_whole_twentieths_whatever_the_grid() {
        let shares = |width: f32, pcts: &[f32]| {
            let mut t = Table::new(1, pcts.len(), width);
            t.props.width = Some(width);
            for (cell, p) in t.rows[0].cells.iter_mut().zip(pcts) {
                cell.props.width = None;
                cell.props.width_pct = Some(*p);
            }
            t
        };
        let t = shares(300.0, &[33.32, 33.34, 33.34]);
        for grid in [[99.95, 100.05, 100.0], [90.0, 110.0, 100.0]] {
            let mut got = grid;
            apply_pct_widths(&t, &mut got, 468.0);
            assert_eq!(got, [100.0, 100.0, 100.0], "under a grid of {grid:?}");
        }
        let t = shares(495.25, &[48.0, 52.0]);
        for twips in [5150.0, 5151.0, 5152.0, 5153.0, 5154.0] {
            let mut got = [495.25 - twips / 20.0, twips / 20.0];
            apply_pct_widths(&t, &mut got, 468.0);
            assert!((got[1] - 257.55).abs() < 1e-3 && (got[0] + got[1] - 495.25).abs() < 1e-3, "under {twips} twentieths: {got:?}");
        }
    }

    /// #6575 review: a table with its own width keeps a column for every share until
    /// `table_frame` gives the grid that width, however small the grid in the file.
    #[test]
    fn shares_of_a_table_with_its_own_width_keep_their_columns_until_it_is_applied() {
        let mut t = Table::new(1, 2, 400.0);
        t.props.width = Some(400.0);
        t.props.fixed = true;
        t.rows[0].cells.truncate(1);
        let cell = &mut t.rows[0].cells[0];
        (cell.props.span, cell.props.width, cell.props.width_pct) = (2, None, Some(100.0));
        let mut got = [0.001, 0.001];
        apply_pct_widths(&t, &mut got, 468.0);
        assert!(got.iter().all(|w| *w > 0.0) && (got[0] - got[1]).abs() < 1e-9, "{got:?}");
    }

    /// #6606 review: a table with a width of its own keeps it when a nearly empty column takes
    /// its 4 pt: they come out of the column the table is stretched by.
    #[test]
    fn a_stretched_table_keeps_its_width_beside_a_nearly_empty_column() {
        let mut table = Table::new(1, 2, 100.0);
        table.rows[0].cells.iter_mut().for_each(|c| c.props.width = None);
        let mut grid = [50.0, 50.0];
        autofit(&mut grid, &[(20.0, 20.0), (0.0, 0.0)], &table, 468.0, None, Some(100.0));
        assert!((grid.iter().sum::<f32>() - 100.0).abs() < 0.01 && grid[1] >= 4.0 - 0.01 && grid[0] > grid[1], "{grid:?}");
        // The other column may give all it has above its own 4 pt.
        let mut table = Table::new(1, 2, 8.0);
        table.rows[0].cells.iter_mut().for_each(|c| c.props.width = None);
        let mut grid = [4.0, 4.0];
        autofit(&mut grid, &[(2.0, 2.0), (0.0, 0.0)], &table, 468.0, None, Some(8.0));
        assert!(grid.iter().all(|w| (w - 4.0).abs() < 0.01), "{grid:?}");
    }

    #[test]
    fn autofit_exhausts_donors() {
        crate::test_fonts();
        let table = Table::new(1, 2, 50.0);
        let mut grid = [30.0, 20.0];
        autofit(&mut grid, &[(25.0, 25.0), (40.0, 40.0)], &table, 50.0, None, None);
        assert_eq!(grid, [25.0, 40.0]);
    }

    #[test]
    fn autofit_keeps_fitting_widths() {
        crate::test_fonts();
        let table = Table::new(1, 3, 120.0);
        let mut grid = [30.0, 40.0, 50.0];
        autofit(&mut grid, &[(10.0, 10.0), (20.0, 20.0), (30.0, 30.0)], &table, 120.0, None, None);
        assert_eq!(grid, [30.0, 40.0, 50.0]);
    }
}
