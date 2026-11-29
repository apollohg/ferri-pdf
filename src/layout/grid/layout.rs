use super::{
    BaselineContribution, Plan,
    items::{Baselines, Item},
    tracks::TrackGeometry,
};
use crate::document::{BlockBox, BlockContent, ChildEnds};
use crate::grid::{AvailableSpace, MaxSizing, MinSizing, SizeBounds, SizingItem};
use crate::layout::measure::{BlockSource, Failure};
use crate::layout::{
    LayoutError,
    geometry::{HorizontalBox, VerticalBox},
    margin::MarginStrut,
    measure::{
        BlockEdge, FlowItem, ItemMetrics, MeasuredBlock, MeasuredCell, MeasuredRow, Measurer,
        PositionedFlow,
    },
};
use crate::style::{Alignment, BreakBetween, COLUMNS, Overflow, ROWS};
use std::{ops::Range, rc::Rc};

/// What measuring the items of a grid container takes of the container (CSS Grid 1 §12).
struct GridContext<'a> {
    block: BlockSource<'a>,
    child_ends: ChildEnds,
    top: f32,
    bottom: f32,
    /// Whether the container is a subgrid in its rows.
    inherited_rows: bool,
    vertical: VerticalBox,
    definite: Option<f32>,
    plan: Plan<'a>,
    columns: Rc<TrackGeometry>,
    /// Whether a percentage height of each item cycles through the intrinsic rows it spans.
    cyclic_tracks: Vec<bool>,
    fixed_heights: Vec<Option<f32>>,
    /// The content box the items are placed in.
    parent: HorizontalBox,
}

/// The contributions of a grid container's items to its rows, with the baselines they share
/// and the items measured for them.
struct RowContributions<'a> {
    baselines: Baselines,
    descendant_baselines: Vec<(usize, BaselineContribution)>,
    /// The row contributions of each subgridded item's descendants.
    descendants: Vec<(usize, Vec<SizingItem>)>,
    baseline_items: Vec<BaselineContribution>,
    items: Vec<Item<'a>>,
    contributions: Vec<SizingItem>,
}

/// A grid container's sized rows and its used height.
struct GridRows {
    rows: Rc<TrackGeometry>,
    height: f32,
    content: f32,
    constrained: bool,
    baseline_groups: Rc<[f32]>,
    row_contributions: Option<Rc<[SizingItem]>>,
    baseline_contributions: Option<Rc<[BaselineContribution]>>,
}

/// The cells of a grid container's items laid out in their areas, with the baselines they
/// share.
struct GridCells<'a> {
    cells: Vec<MeasuredCell<'a>>,
    baselines: Baselines,
}

/// Measures a grid container. Its items' measurements nest the containers inside them, so
/// each step of the algorithm keeps a frame of its own, apart from the items it measures.
pub(crate) fn measure<'a>(
    measurer: &mut Measurer<'a>,
    block: impl Into<BlockSource<'a>>,
    geometry: &HorizontalBox,
    containing_height: Option<f32>,
    used_height: Option<f32>,
) -> Result<MeasuredBlock<'a>, Failure> {
    let context = grid_context(
        measurer,
        block.into(),
        geometry,
        containing_height,
        used_height,
    )?;
    let mut contributions = RowContributions::new(&context);
    for index in 0..context.plan.children.len() {
        contributions.measure_item(measurer, &context, geometry, index)?;
    }
    let (baseline_groups, realign) = contributions.align_baselines();
    contributions.realign_descendants(measurer, &context, &baseline_groups, &realign)?;
    let rows = size_rows(measurer, &context, &mut contributions, baseline_groups)?;
    let mut cells = GridCells::new(&context, &contributions.baselines);
    for (index, item) in contributions.items.into_iter().enumerate() {
        cells.measure_item(measurer, &context, (geometry, &rows), (index, item))?;
    }
    Ok(finish_grid(
        measurer,
        context,
        (geometry, containing_height),
        rows,
        cells,
    ))
}

#[inline(never)]
fn grid_context<'a>(
    measurer: &mut Measurer<'a>,
    block: BlockSource<'a>,
    geometry: &HorizontalBox,
    containing_height: Option<f32>,
    used_height: Option<f32>,
) -> Result<GridContext<'a>, Failure> {
    let style = block.style();
    let top = geometry.padding[0] + geometry.border[0];
    let bottom = geometry.padding[2] + geometry.border[2];
    let inherited_rows = super::sizing::shared(style, ROWS)
        && measurer
            .grid_parent
            .as_ref()
            .is_some_and(|parent| parent.matches(block.block));
    let heights = measurer.native_vertical(block.block).map_or_else(
        || super::sizing::constraints(style, ROWS, containing_height, top + bottom, inherited_rows),
        |vertical| vertical.constraints(),
    );
    let row_bounds = SizeBounds {
        min: heights.minimum,
        max: heights.maximum,
    };
    let vertical = measurer.vertical_box(
        block,
        VerticalBox::new(style, geometry, containing_height)
            .with_constraints(heights)
            .with_used_height(used_height),
    );
    let definite = vertical.definite();
    let plan = Plan::new(
        block,
        measurer,
        [definite, Some(geometry.width)],
        [row_bounds, SizeBounds::default()],
    )?;
    let columns = Rc::new(plan.sizes(
        COLUMNS,
        Some(geometry.width),
        &plan.column_contributions(
            measurer,
            geometry.width,
            plan.gap(COLUMNS, Some(geometry.width)),
        )?,
        AvailableSpace::Definite(geometry.width),
        matches!(style.flex.justify, Alignment::Normal | Alignment::Stretch),
        measurer,
    )?);
    let row_sizing = plan.topology.axes[ROWS].sizing(definite);
    let intrinsic_rows: Vec<_> = row_sizing
        .iter()
        .map(|track| {
            if matches!(track.max, MaxSizing::Flex(_)) && definite.is_some() {
                matches!(track.min, MinSizing::MinContent | MinSizing::MaxContent)
            } else {
                !matches!(
                    (track.min, track.max),
                    (MinSizing::Fixed(_), MaxSizing::Fixed(_))
                )
            }
        })
        .collect();
    let cyclic_tracks = plan
        .topology
        .placement
        .areas
        .iter()
        .map(|area| {
            intrinsic_rows[area[ROWS].clone()]
                .iter()
                .any(|value| *value)
        })
        .collect();
    let fixed_heights = plan
        .topology
        .placement
        .areas
        .iter()
        .map(|area| {
            super::tracks::fixed_extent(
                &row_sizing[area[ROWS].clone()],
                &plan.topology.axes[ROWS].collapsed[area[ROWS].clone()],
                plan.gap(ROWS, definite),
            )
        })
        .collect();
    let mut parent = geometry.clone();
    parent.containing_rtl = style.used_rtl();
    Ok(GridContext {
        block,
        child_ends: ChildEnds::new([block.block]),
        top,
        bottom,
        inherited_rows,
        vertical,
        definite,
        plan,
        columns,
        cyclic_tracks,
        fixed_heights,
        parent,
    })
}

/// Grid item `index` in its column area, before the rows are sized.
#[inline(never)]
fn grid_item<'a>(
    measurer: &Measurer<'a>,
    context: &GridContext<'a>,
    geometry: &HorizontalBox,
    index: usize,
) -> Result<Item<'a>, Failure> {
    let plan = &context.plan;
    let area = &plan.topology.placement.areas[index];
    let mut item = Item::new(
        plan.children[index],
        context.columns.area(area[COLUMNS].clone()),
        &context.parent,
        context.block.style(),
        context.fixed_heights[index],
        plan.trimmed_sides(index),
        measurer,
    )?;
    item.inline_definite = plan.definite_columns(index, geometry.width, measurer);
    item.inherit(
        plan.child_context(index),
        [None, Some(context.columns.clone())],
    );
    Ok(item)
}

impl<'a> RowContributions<'a> {
    #[inline(never)]
    fn new(context: &GridContext<'a>) -> Self {
        let plan = &context.plan;
        let mut baselines = Baselines::new(plan.topology.placement.tracks[ROWS]);
        if context.inherited_rows
            && let Some(groups) = plan
                .inherited
                .as_ref()
                .and_then(|parent| parent.baseline_groups(plan.gap(ROWS, context.definite)))
        {
            baselines.groups = groups;
        }
        Self {
            baselines,
            descendant_baselines: Vec::new(),
            descendants: Vec::new(),
            baseline_items: Vec::new(),
            items: Vec::with_capacity(plan.children.len()),
            contributions: Vec::with_capacity(plan.children.len()),
        }
    }

    /// Measures grid item `index` at its automatic height and adds its contributions.
    fn measure_item(
        &mut self,
        measurer: &mut Measurer<'a>,
        context: &GridContext<'a>,
        geometry: &HorizontalBox,
        index: usize,
    ) -> Result<(), Failure> {
        let item = grid_item(measurer, context, geometry, index)?;
        let measured = item.metrics(measurer, context.fixed_heights[index])?;
        self.push(measurer, context, (index, item), &measured)
    }

    /// Adds `item`, grid item `index` `measured` at its automatic height, with its
    /// contribution to its rows and those of the subgridded rows inside it.
    #[inline(never)]
    fn push(
        &mut self,
        measurer: &Measurer<'a>,
        context: &GridContext<'a>,
        (index, item): (usize, Item<'a>),
        measured: &ItemMetrics,
    ) -> Result<(), Failure> {
        let plan = &context.plan;
        let area = &plan.topology.placement.areas[index];
        let source = item.source;
        let definite = context.definite;
        self.baselines.push(
            &area[ROWS],
            [
                item.baseline(measured, context.cyclic_tracks[index]),
                item.last_descent(measured, context.cyclic_tracks[index]),
            ],
        );
        let constraints = item.height(context.fixed_heights[index]);
        let margins = item.margins[0].unwrap_or(0.0) + item.margins[2].unwrap_or(0.0);
        let shared = super::sizing::shared(source.style(), ROWS);
        if let Some(rows) = &measured.grid_rows {
            let sides = item.row_edges();
            let parent_gap = plan.gap(ROWS, definite);
            let child_gap = source.style().flex.gap[ROWS].resolve_normal(0.0, parent_gap);
            if let Some(items) = &measured.grid_baselines {
                measurer.work.spend(items.len().saturating_mul(4).max(1))?;
                let sizes: Vec<_> = items.iter().map(|item| item.contribution.clone()).collect();
                let projected = crate::grid::subgrid_contributions(
                    &sizes,
                    area[ROWS].clone(),
                    false,
                    sides,
                    child_gap - parent_gap,
                )?;
                for (source, contribution) in items.iter().zip(projected) {
                    let edge = if source.contribution.tracks.start == 0 {
                        sides[0]
                    } else {
                        (child_gap - parent_gap) / 2.0
                    };
                    let baseline = source.baseline + edge;
                    let row = contribution.tracks.start;
                    self.baselines.groups[row] = self.baselines.groups[row].max(baseline);
                    self.descendant_baselines.push((
                        index,
                        BaselineContribution {
                            contribution,
                            baseline,
                        },
                    ));
                }
            }
            self.descendants.push((
                index,
                item.project_rows(rows, area[ROWS].clone(), parent_gap, measurer)?,
            ));
        }
        let outer = if shared {
            item.vertical_edges()
        } else {
            measured.height
        } + margins;
        self.contributions.push(SizingItem {
            tracks: area[ROWS].clone(),
            min_content: outer,
            max_content: outer,
            minimum: if constraints.specified.is_some() {
                outer
            } else {
                constraints.minimum + item.vertical_edges() + margins
            },
            content_minimum: (!shared
                && source
                    .style()
                    .min_height
                    .is_auto_block_size(source.image().is_some())
                && matches!(
                    source.style().overflow[1],
                    Overflow::Visible | Overflow::Clip
                ))
            .then(|| {
                let edges = item.vertical_edges() + margins;
                constraints.automatic_minimum((outer - edges).max(0.0)) + edges
            }),
        });
        self.items.push(item);
        Ok(())
    }

    /// Shims the items' contributions by the space baseline alignment adds to them and adds
    /// the subgridded descendants' baseline contributions; returns the baseline groups and
    /// whether each item's descendants lie above them, to be measured again at them.
    #[inline(never)]
    fn align_baselines(&mut self) -> (Rc<[f32]>, Vec<bool>) {
        for (index, contribution) in self.contributions.iter_mut().enumerate() {
            super::items::add_baseline_shim(contribution, self.baselines.shim(index));
            let (row, baseline) = self.baselines.items[index];
            if baseline.is_some() {
                self.baseline_items.push(BaselineContribution {
                    contribution: contribution.clone(),
                    baseline: self.baselines.groups[row],
                });
            }
        }
        let baseline_groups: Rc<[f32]> = Rc::from(self.baselines.groups.clone());
        let mut realign = vec![false; self.items.len()];
        for (index, mut item) in std::mem::take(&mut self.descendant_baselines) {
            let target = self.baselines.groups[item.contribution.tracks.start];
            realign[index] |= target > item.baseline;
            super::items::add_baseline_shim(&mut item.contribution, target - item.baseline);
            item.baseline = target;
            self.contributions.push(item.contribution.clone());
            self.baseline_items.push(item);
        }
        (baseline_groups, realign)
    }

    /// Adds the subgridded descendants' row contributions, measuring those of the items
    /// `realign` names again at `baseline_groups`.
    fn realign_descendants(
        &mut self,
        measurer: &mut Measurer<'a>,
        context: &GridContext<'a>,
        baseline_groups: &Rc<[f32]>,
        realign: &[bool],
    ) -> Result<(), Failure> {
        for (index, mut projected) in std::mem::take(&mut self.descendants) {
            if realign[index] {
                let item = &mut self.items[index];
                item.parent = item
                    .parent
                    .clone()
                    .map(|parent| parent.with_baselines(baseline_groups.clone()));
                let measured = item.measure(measurer, context.fixed_heights[index], None)?;
                let rows = measured
                    .grid
                    .as_ref()
                    .and_then(|grid| grid.row_contributions.as_deref())
                    .ok_or(LayoutError::InvalidGridStructure)?;
                projected = item.project_rows(
                    rows,
                    context.plan.topology.placement.areas[index][ROWS].clone(),
                    context.plan.gap(ROWS, context.definite),
                    measurer,
                )?;
            }
            self.contributions.extend(projected);
        }
        Ok(())
    }
}

/// Sizes the container's rows by its items' `contributions` and resolves its used height.
#[inline(never)]
fn size_rows<'a>(
    measurer: &Measurer<'a>,
    context: &GridContext<'a>,
    contributions: &mut RowContributions<'a>,
    baseline_groups: Rc<[f32]>,
) -> Result<GridRows, Failure> {
    let GridContext {
        block,
        top,
        bottom,
        inherited_rows,
        ref vertical,
        definite,
        ref plan,
        ..
    } = *context;
    let style = block.style();
    let baseline_contributions =
        inherited_rows.then(|| Rc::from(std::mem::take(&mut contributions.baseline_items)));
    let contributions = &contributions.contributions;
    let row_contributions = inherited_rows.then(|| Rc::from(contributions.clone()));
    let rows = plan.sizes(
        ROWS,
        definite,
        contributions,
        definite.map_or(AvailableSpace::MaxContent, AvailableSpace::Definite),
        matches!(
            style.flex.align_content,
            Alignment::Normal | Alignment::Stretch
        ),
        measurer,
    )?;
    let height = vertical.used_height(top + rows.extent() + bottom);
    if !height.is_finite() {
        return Err(LayoutError::NonFiniteBlockGeometry {
            block: std::ptr::from_ref(block.block),
        }
        .into());
    }
    let content = (height - top - bottom).max(0.0);
    let rows = if definite.is_none() {
        plan.sizes(
            ROWS,
            Some(content),
            contributions,
            AvailableSpace::Definite(content),
            matches!(
                style.flex.align_content,
                Alignment::Normal | Alignment::Stretch
            ),
            measurer,
        )?
    } else {
        rows
    };
    Ok(GridRows {
        constrained: definite.is_some() || rows.extent() > content,
        rows: Rc::new(rows),
        height,
        content,
        baseline_groups,
        row_contributions,
        baseline_contributions,
    })
}

/// Grid item `index`, `item` before the rows were sized, in its grid area once they are, with
/// the area's extent in the rows.
#[inline(never)]
fn area_item<'a>(
    measurer: &Measurer<'a>,
    context: &GridContext<'a>,
    geometry: &HorizontalBox,
    rows: &GridRows,
    (index, item): (usize, Item<'a>),
) -> Result<(Item<'a>, Range<f32>), Failure> {
    let plan = &context.plan;
    let area = &plan.topology.placement.areas[index];
    let range = rows.rows.area(area[ROWS].clone());
    let mut item = if item.source.image().is_some() {
        Item::new(
            item.source,
            context.columns.area(area[COLUMNS].clone()),
            &context.parent,
            context.block.style(),
            Some(range.end - range.start),
            plan.trimmed_sides(index),
            measurer,
        )?
    } else {
        item
    };
    item.inline_definite = plan.definite_columns(index, geometry.width, measurer);
    item.inherit(
        plan.child_context(index)
            .map(|parent| parent.with_baselines(rows.baseline_groups.clone())),
        [Some(rows.rows.clone()), Some(context.columns.clone())],
    );
    Ok((item, range))
}

impl<'a> GridCells<'a> {
    #[inline(never)]
    fn new(context: &GridContext<'a>, baselines: &Baselines) -> Self {
        let mut final_baselines = Baselines::new(context.plan.topology.placement.tracks[ROWS]);
        final_baselines.groups.clone_from(&baselines.groups);
        final_baselines
            .last_groups
            .clone_from(&baselines.last_groups);
        Self {
            cells: Vec::with_capacity(context.plan.children.len()),
            baselines: final_baselines,
        }
    }

    /// Lays grid item `index`, `item` before the rows were sized, out in its area of `rows`
    /// and adds its cell.
    fn measure_item(
        &mut self,
        measurer: &mut Measurer<'a>,
        context: &GridContext<'a>,
        (geometry, rows): (&HorizontalBox, &GridRows),
        (index, item): (usize, Item<'a>),
    ) -> Result<(), Failure> {
        let (item, range) = area_item(measurer, context, geometry, rows, (index, item))?;
        let measured = item.measure_area(measurer, range.end - range.start)?;
        self.push(context, index, (&item, range), measured);
        Ok(())
    }

    /// Adds `item`, grid item `index` `measured` in its area `range` of the rows.
    #[inline(never)]
    fn push(
        &mut self,
        context: &GridContext<'a>,
        index: usize,
        (item, range): (&Item<'a>, Range<f32>),
        measured: MeasuredBlock<'a>,
    ) {
        let metrics = ItemMetrics::of(&measured);
        self.baselines.push(
            &context.plan.topology.placement.areas[index][ROWS],
            [
                item.baseline(&metrics, context.cyclic_tracks[index]),
                item.last_descent(&metrics, context.cyclic_tracks[index]),
            ],
        );
        let offset = range.start + item.top(range.end - range.start, measured.height);
        self.cells.push(MeasuredCell {
            clipped_height: None,
            after_events: context
                .child_ends
                .events_after(context.block.block, item.source)
                .collect(),
            grid_cell: None,
            backgrounds: Vec::new(),
            block: measured,
            offset,
            paint_offset: None,
            stretch: false,
            after: item.margins[2].unwrap_or(0.0),
            flex_item: true,
        });
    }
}

/// The grid container's box around its laid-out cells.
#[inline(never)]
fn finish_grid<'a>(
    measurer: &mut Measurer<'a>,
    context: GridContext<'a>,
    (geometry, containing_height): (&HorizontalBox, Option<f32>),
    rows: GridRows,
    cells: GridCells<'a>,
) -> MeasuredBlock<'a> {
    let GridContext {
        block,
        top,
        bottom,
        definite,
        plan,
        columns,
        ..
    } = context;
    let GridRows {
        rows,
        height,
        content,
        constrained,
        baseline_groups,
        row_contributions,
        baseline_contributions,
    } = rows;
    let GridCells {
        mut cells,
        baselines: final_baselines,
    } = cells;
    let style = block.style();
    for (index, cell) in cells.iter_mut().enumerate() {
        cell.offset += final_baselines.offset(index);
    }
    let container_baselines = final_baselines.container(&cells, &plan.topology.placement.areas);
    let mut grid_rows = super::Rows {
        source_order: plan.source_order.clone(),
        tracks: plan.topology.axes[ROWS]
            .sizing(Some(content))
            .iter()
            .enumerate()
            .map(|(index, track)| super::fragmentation::Row {
                area: rows.area(index..index + 1),
                first_fragment: 0.0,
                kept_fragments: [0.0; 2],
                grows: !matches!(track.min, MinSizing::Fixed(_))
                    || (definite.is_none() && matches!(track.max, MaxSizing::Flex(_))),
                edges: [BreakBetween::Auto; 2],
            })
            .collect(),
        items: Default::default(),
    };
    for (cell, area) in cells.iter().zip(&plan.topology.placement.areas) {
        let range = area[ROWS].clone();
        grid_rows.items.insert(
            std::ptr::from_ref::<BlockBox>(cell.block.source),
            range.clone(),
        );
        let first = &mut grid_rows.tracks[range.start];
        first.first_fragment = first.first_fragment.max(
            (cell.offset - first.area.start + cell.block.first_fragment)
                .min(first.area.end - first.area.start),
        );
        first.edges[0] = first.edges[0].combine(cell.block.break_before);
        let last = &mut grid_rows.tracks[range.end - 1].edges[1];
        *last = last.combine(cell.block.break_after);
    }
    grid_rows.resolve_keeps();
    let row_edges = [
        grid_rows
            .tracks
            .first()
            .map_or(BreakBetween::Auto, |row| row.edges[0]),
        grid_rows
            .tracks
            .last()
            .map_or(BreakBetween::Auto, |row| row.edges[1]),
    ];
    let has_forced = cells.iter().any(|cell| cell.block.has_forced)
        || grid_rows
            .tracks
            .iter()
            .any(|row| row.edges.iter().any(|edge| edge.is_forced()));
    let mut items = vec![FlowItem::Edge(BlockEdge::Start, top)];
    items.extend(
        block
            .block
            .leading_events()
            .map(|event| FlowItem::Events(std::slice::from_ref(event))),
    );
    for child in block.children() {
        if let BlockContent::Positioned(child) = child {
            let (justify, justify_overflow) = child
                .style()
                .grid
                .used_justify_self(style.grid.default_justify());
            let (align, align_overflow) = child.style().flex.used_align_self(&style.flex);
            items.push(FlowItem::Positioned(PositionedFlow {
                block: child,
                left: geometry.x,
                right: geometry.x + geometry.width,
                margin: 0.0,
                alignment: Some(crate::layout::positioned::StaticAlignment {
                    content: [geometry.width, content],
                    row: true,
                    // The inline axis runs right to left, so a `safe` fallback starts at the
                    // right edge; the physical alignments ignore it.
                    main_reverse: style.used_rtl(),
                    cross_reverse: false,
                    justify: super::items::physical_alignment(
                        justify,
                        style.used_rtl(),
                        child.style().used_rtl(),
                    ),
                    justify_overflow,
                    align: super::items::physical_alignment(align, false, false),
                    align_overflow,
                }),
            }));
        }
    }
    let first_fragment = grid_rows.tracks.first().map_or(0.0, |row| {
        row.area.start
            + row.required(
                (measurer.page_height - top - bottom).max(0.0),
                measurer.fragmentainer == crate::layout::breaks::Fragmentainer::Page,
            )
    });
    items.push(FlowItem::Row(Box::new(MeasuredRow {
        grid: Some(Rc::new(grid_rows)),
        baselines: Some(container_baselines),
        collapsed: Vec::new(),
        background_rows: Vec::new(),
        cell_heights: Vec::new(),
        height: content,
        first_fragment,
        paints: Vec::new(),
        after: Vec::new(),
        targets: Vec::new(),
        cells,
        break_before: row_edges[0],
        break_after: row_edges[1],
        band: None,
    })));
    let first_fragment = crate::layout::breaks::first_fragment(&items) + bottom;
    items.push(FlowItem::Edge(BlockEdge::End, bottom));
    let overflow_height = crate::layout::measure::overflow_height(&items).max(height);
    let first_fragment = if measurer.fragmentainer.keeps(style)
        && !has_forced
        && overflow_height <= measurer.page_height
    {
        overflow_height
    } else {
        first_fragment
    };
    let edges = measurer.fragmentainer.edges(style);
    let (break_before, break_after) = crate::layout::breaks::boundaries(style, &items, edges);
    let item_indices = plan
        .children
        .iter()
        .enumerate()
        .map(|(index, source)| (std::ptr::from_ref::<BlockBox>(*source), index))
        .collect();
    let grid = Some(Rc::new(super::Geometry {
        row_contributions,
        baseline_contributions,
        baseline_groups,
        plan,
        rows,
        columns: std::cell::RefCell::new([(geometry.width.to_bits(), columns)].into()),
        items: item_indices,
    }));
    MeasuredBlock {
        frame_key: None,
        frame_owner: None,
        math: None,
        grid,
        source: block.block,
        geometry: geometry.clone(),
        containing_height,
        style,
        canvas_source: block.is_canvas_source(),
        offset: style.relative_offset(
            geometry.containing_width,
            containing_height,
            geometry.containing_rtl,
        ),
        before: MarginStrut::edge(block.block, 0, geometry.containing_width),
        after: MarginStrut::edge(block.block, 2, geometry.containing_width),
        clearance_before: None,
        clearance_target: measurer
            .clearance_targets
            .get(&std::ptr::from_ref::<BlockBox>(block.block))
            .copied(),
        through: false,
        height,
        sizing: None,
        constrained,
        independent: true,
        overflow_height,
        first_fragment,
        has_forced,
        break_before,
        break_after,
        items,
        paint: measurer.box_paint(block, geometry),
        navigation: block.navigation(),
        end_space: bottom,
        start_space: top,
        repeat_space: 0.0,
        marker: None,
        table: None,
        continues: false,
        spanner_fragment: None,
        line_fragments: Vec::new(),
    }
}
