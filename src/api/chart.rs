use super::ChartBehavior;
use crate::model::{
    chart_model::{ChartModel, ChartModelError, ChartModelOptions},
    data_consumer::{BuiltInSeriesDataItem, TimedData},
    data_layer::{DataLayer, DataLayerError, SeriesId},
    get_series_plot_row_creator::create_builtin_plot_row,
    horz_scale_behavior_time::{
        horz_scale_behavior_time::HorzScaleBehaviorTime,
        time_utils::TimeConversionError,
        types::{Time, UtcTimestamp},
    },
    localization_options::LocalizationOptions,
    pane::PriceScalePosition,
    plot_data::MutablePlotRow,
    series_options::{SeriesOptionsMap, SeriesType},
    time_data::TimePointIndex,
    time_scale::TimeScale,
    time_scale_options::HorzScaleOptions,
};
use crate::renderers::{grid_renderer::PixelRatio, price_axis_renderer::AxisBounds};
use crate::ui::{
    chart_frame::{ChartFrameError, IcedAxisMeasurer, IcedChartFrame},
    multi_pane_frame::{
        IcedMultiPaneChartFrame, MultiPaneChartFrameInput, MultiPaneChartFrameOwner,
        MultiPaneChartFrameSnapshot, SeriesPaneView,
    },
    price_axis::AxisFontResolver,
};
use crate::views::time_scale_animation::TimeScaleAnimationController;
use std::time::Instant;
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Debug)]
pub enum ChartError {
    /// Owned application-defined cause; no Send/Sync requirement.
    CustomBehavior(Box<dyn std::error::Error>),
    Screenshot(super::ScreenshotError),
    OptionsChart(crate::model::horz_scale_behavior_price::OptionsChartError),
    OptionsData(DataLayerError<crate::model::horz_scale_behavior_price::OptionsChartError>),
    YieldCurve(crate::model::yield_curve_horz_scale_behavior::YieldCurveError),
    YieldData(DataLayerError<crate::model::yield_curve_horz_scale_behavior::YieldCurveError>),
    UnknownPrimitive(super::PrimitiveId),
    InvalidUpDownOptions,
    InvalidUpDownDeadline,
    Model(ChartModelError),
    Frame(ChartFrameError),
    PriceAxis(crate::model::axis_snapshots::PriceAxisOptionsError),
    Data(DataLayerError<TimeConversionError>),
    Time(TimeConversionError),
    UnknownSeries(SeriesId),
    UnsupportedSeries,
    HistoricalUpdateWithConflation(SeriesId),
    UnsupportedSeriesPatchMode,
    InvalidSeriesPatch {
        index: usize,
        reason: SeriesPatchError,
    },
    InvalidData {
        index: usize,
    },
    InvalidDataQuery,
    InvalidPriceRange,
    UnorderedData {
        index: usize,
    },
    IdExhausted,
    InvalidInteraction,
    InvalidMarker {
        index: usize,
    },
    UnknownMarkerCollection(super::MarkerCollectionId),
}
/// One edit in a fixed-interval UTC series batch.
pub enum SeriesPatch<T, M = ()> {
    Upsert {
        series: SeriesId,
        item: BuiltInSeriesDataItem<T, M>,
    },
    Remove {
        series: SeriesId,
        time: T,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeriesPatchError {
    UnknownSeries,
    UnsupportedSeries,
    ConflatedSeries,
    InvalidTime,
    MisalignedTime,
    InvalidData,
    DuplicateSlot,
}

impl std::fmt::Display for ChartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ChartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CustomBehavior(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}
impl From<ChartModelError> for ChartError {
    fn from(e: ChartModelError) -> Self {
        Self::Model(e)
    }
}
impl From<DataLayerError<TimeConversionError>> for ChartError {
    fn from(e: DataLayerError<TimeConversionError>) -> Self {
        Self::Data(e)
    }
}
pub(super) static NEXT_SERIES: AtomicU64 = AtomicU64::new(1);

/// Owns data normalization and model mutation together. IDs are not reused.
/// Data operations are synchronous; prepare a frame after a batch of operations.
pub struct Chart<B: ChartBehavior = HorzScaleBehaviorTime, M: Clone + 'static = ()> {
    pub(super) event_interests: super::EventInterests,
    pub(super) pending_events: super::events::EventQueue<B::Item, M>,
    pub(super) range_observer: Option<
        crate::helpers::delegate::Subscription<
            crate::model::time_scale::VisibleRangeChange<B::Item>,
        >,
    >,
    last_axis_size: Option<AxisBounds>,
    pub(super) up_down:
        BTreeMap<super::PrimitiveId, super::up_down_markers::Controller<B::Item, B::Key>>,
    pub(super) primitive_edit: Option<super::primitive_editing::EditSession>,
    pub(super) pending_edit_cancellation: bool,
    pub(crate) extension_order: u64,
    pub(crate) marker_orders: BTreeMap<super::MarkerCollectionId, u64>,
    pub(super) last_primitive: Option<super::PrimitiveHit>,
    empty_frame: IcedChartFrame,
    pub(crate) primitives: Vec<super::primitives::Attachment<B, M>>,
    pub(crate) primitive_panes: Vec<super::PrimitivePaneId>,
    hovered_series_on_top: bool,
    pub(super) last_hit: Option<super::ChartHit>,
    pub(crate) model: ChartModel<B, M>,
    pub(super) layer: DataLayer<B, M>,
    pub(crate) size: iced::Size,
    pub(crate) ratio: f32,
    pub(crate) plot_pan: Option<super::interaction::PlotPan>,
    pub(super) touch_options: super::TouchNavigationOptions,
    pub(super) kinetic_options: super::KineticScrollOptions,
    pub(super) axis_options: super::AxisInteractionOptions,
    pub(super) mouse_options: super::MouseNavigationOptions,
    pub(super) kinetic: Option<crate::model::kinetic_animation::KineticSampler>,
    pub(super) touch_pending_pan: Option<(iced::Point, std::time::Instant)>,
    pub(super) touch_tracking: bool,
    pub(super) touch_epoch: u64,
    pub(crate) active_time_axis: bool,
    pub(crate) active_price_axis: Option<(usize, crate::model::axis_snapshots::PriceAxisSide)>,
    pub(super) kinds: BTreeMap<SeriesId, SeriesType>,
    pub(super) views: Vec<Vec<(SeriesId, SeriesPaneView)>>,
    pub(super) owner: MultiPaneChartFrameOwner,
    pub(crate) controller: TimeScaleAnimationController,
    pub(super) frame: IcedMultiPaneChartFrame,
    pub(super) displayed_frame_valid: bool,
    prepared_revision: Option<u64>,
    fonts: AxisFontResolver,
    pub(super) background: String,
    pub(super) separator: String,
    pub(super) separator_hover: String,
    pub(super) hover_color: iced::Color,
    pub(crate) resize_panes: bool,
    pub(crate) revision: u64,
}
impl Default for Chart {
    fn default() -> Self {
        Self::new(ChartModelOptions::default())
    }
}
impl Chart {
    /// Validates chart presentation and its sRGB output target immediately.
    pub fn try_new(options: ChartModelOptions) -> Result<Self, ChartError> {
        Self::try_new_with_metadata(options)
    }
    pub fn new(options: ChartModelOptions) -> Self {
        Self::new_with_metadata(options)
    }
}
impl<M: Clone + 'static> Chart<HorzScaleBehaviorTime, M> {
    pub fn try_new_with_metadata(options: ChartModelOptions) -> Result<Self, ChartError> {
        options.validate_color_space()?;
        let chart = Self::new_with_metadata(options);
        chart.model.preview_runtime_options(&Default::default())?;
        Ok(chart)
    }
    /// Enable sparse fixed-interval UTC coordinates before loading series data.
    pub fn enable_fixed_utc(&mut self, interval_ms: u32) -> Result<(), ChartError> {
        let scale = self.model.time_scale();
        if interval_ms == 0 || scale.has_points() || scale.is_numeric() {
            return Err(ChartError::UnsupportedSeriesPatchMode);
        }
        self.model.enable_fixed_utc(interval_ms);
        self.layer.enable_fixed_utc();
        Ok(())
    }

    /// Atomically edit built-in series on the fixed UTC grid.
    pub fn apply_series_patch(&mut self, ops: Vec<SeriesPatch<Time, M>>) -> Result<(), ChartError>
    where
        M: PartialEq,
    {
        use self::SeriesPatchError as Reason;
        use crate::model::ihorz_scale_behavior::HorzScaleBehavior;
        if ops.is_empty() {
            return Ok(());
        }
        let scale = self.model.time_scale();
        let n = scale
            .fixed_utc_interval_ms()
            .ok_or(ChartError::UnsupportedSeriesPatchMode)?;
        let behavior = scale.behavior();
        let mut keys = std::collections::BTreeSet::new();
        let mut patch = Vec::with_capacity(ops.len());
        let mut parser = self.color_parser();
        for (index, op) in ops.into_iter().enumerate() {
            let invalid = |reason| ChartError::InvalidSeriesPatch { index, reason };
            let (series, time, item) = match op {
                SeriesPatch::Upsert { series, item } => (series, item.time().clone(), Some(item)),
                SeriesPatch::Remove { series, time } => (series, time, None),
            };
            let kind = self.kind(series).map_err(|_| {
                if self.model.pane_for_series(series).is_some() {
                    invalid(Reason::UnsupportedSeries)
                } else {
                    invalid(Reason::UnknownSeries)
                }
            })?;
            let threshold = self
                .model
                .series(series)
                .and_then(|series| series.common_options().conflation_threshold_factor);
            self.check_historical_conflation(series, true, threshold)
                .map_err(|_| invalid(Reason::ConflatedSeries))?;
            let internal = behavior
                .to_internal(&time)
                .map_err(|_| invalid(Reason::InvalidTime))?;
            let seconds = internal.timestamp.seconds();
            let millis = TimeScale::<HorzScaleBehaviorTime>::aligned_utc_millis(seconds, n)
                .ok_or_else(|| invalid(Reason::MisalignedTime))?;
            let time = Time::UtcTimestamp(UtcTimestamp::new(millis as f64 / 1000.0));
            let internal = behavior
                .to_internal(&time)
                .map_err(|_| invalid(Reason::InvalidTime))?;
            if !keys.insert((series, behavior.key(&internal))) {
                return Err(invalid(Reason::DuplicateSlot));
            }
            let row = if let Some(mut item) = item {
                *item.time_mut() = time.clone();
                validate_data(
                    behavior,
                    kind,
                    std::slice::from_ref(&item),
                    false,
                    &mut parser,
                    false,
                )
                .map_err(|_| invalid(Reason::InvalidData))?;
                Some(
                    create_builtin_plot_row(
                        kind,
                        internal,
                        TimePointIndex::default(),
                        item,
                        time.clone(),
                    )
                    .map_err(|_| invalid(Reason::InvalidData))?,
                )
            } else {
                None
            };
            patch.push((series, internal, time, row));
        }
        let mut staged = self.layer.stage_builtin_patch();
        if let Some((changed, update)) = staged.apply_builtin_patch(patch) {
            self.model.validate_update(&update, None)?;
            self.layer.commit_builtin_patch(staged);
            self.model.apply_validated_update(update);
            self.revision = self.revision.wrapping_add(1);
            for series in changed {
                self.data_changed(series, super::DataChangeScope::Update);
            }
        }
        Ok(())
    }

    /// Calendar chart with typed metadata. Use `Rc<T>` to share payloads without deep copies.
    /// Existing unit-metadata callers can keep using Chart::new or Default.
    pub fn new_with_metadata(options: ChartModelOptions) -> Self {
        Self::with_behavior(
            options,
            HorzScaleBehaviorTime::default(),
            HorzScaleBehaviorTime::default(),
            HorzScaleOptions::default(),
            LocalizationOptions::new("en-US", "dd MMM 'yy"),
        )
    }
}
impl<B: ChartBehavior, M: Clone + 'static> Chart<B, M> {
    pub(crate) fn with_behavior(
        options: ChartModelOptions,
        data_behavior: B,
        scale_behavior: B,
        scale_options: HorzScaleOptions,
        localization: LocalizationOptions<B::Item>,
    ) -> Self {
        let background = match &options.layout.background {
            crate::model::layout_options::Background::Solid { color } => color.clone(),
            crate::model::layout_options::Background::VerticalGradient { top_color, .. } => {
                top_color.clone()
            }
        };
        let separator = options.layout.panes.separator_color.clone();
        let resize_panes = options.layout.panes.enable_resize;
        let separator_hover = options.layout.panes.separator_hover_color.clone();
        let mut chart = Self {
            event_interests: Default::default(),
            pending_events: Default::default(),
            range_observer: None,
            last_axis_size: None,
            up_down: BTreeMap::new(),
            primitive_edit: None,
            pending_edit_cancellation: false,
            extension_order: 0,
            marker_orders: BTreeMap::new(),
            last_primitive: None,
            empty_frame: Default::default(),
            primitives: vec![],
            primitive_panes: (0..usize::from(options.add_default_pane))
                .map(|_| super::primitives::pane_id())
                .collect(),
            hovered_series_on_top: true,
            last_hit: None,
            size: iced::Size::ZERO,
            ratio: 1.,
            plot_pan: None,
            touch_options: Default::default(),
            kinetic_options: Default::default(),
            axis_options: Default::default(),
            mouse_options: Default::default(),
            kinetic: None,
            touch_pending_pan: None,
            touch_tracking: false,
            touch_epoch: 0,
            active_time_axis: false,
            active_price_axis: None,
            views: (0..usize::from(options.add_default_pane))
                .map(|_| vec![])
                .collect(),
            owner: Default::default(),
            controller: Default::default(),
            prepared_revision: None,
            displayed_frame_valid: false,
            frame: Default::default(),
            fonts: Default::default(),
            background,
            separator,
            separator_hover,
            hover_color: iced::Color::TRANSPARENT,
            resize_panes,
            revision: 0,
            model: ChartModel::new(
                TimeScale::new(scale_behavior, scale_options, localization),
                options,
            ),
            layer: DataLayer::new(data_behavior),
            kinds: BTreeMap::new(),
        };
        chart.layer.set_color_parser(chart.model.color_parser());
        chart
    }
}
impl<B: ChartBehavior, M: Clone + 'static> Chart<B, M> {
    /// Read-only engine inspection; data mutations must pass through this owner.
    pub fn model(&self) -> &ChartModel<B, M> {
        &self.model
    }
    pub fn add_series(
        &mut self,
        options: SeriesOptionsMap,
        pane: usize,
        position: PriceScalePosition,
    ) -> Result<SeriesId, ChartError> {
        crate::model::series::validate_palette(&options, &mut self.color_parser())
            .map_err(|e| ChartError::Model(ChartModelError::Construction(e)))?;
        let kind = match &options {
            SeriesOptionsMap::Line(_) => SeriesType::Line,
            SeriesOptionsMap::Area(_) => SeriesType::Area,
            SeriesOptionsMap::Bar(_) => SeriesType::Bar,
            SeriesOptionsMap::Baseline(_) => SeriesType::Baseline,
            SeriesOptionsMap::Candlestick(_) => SeriesType::Candlestick,
            SeriesOptionsMap::Histogram(_) => SeriesType::Histogram,
            _ => return Err(ChartError::UnsupportedSeries),
        };
        let id = NEXT_SERIES
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(SeriesId::new)
            .map_err(|_| ChartError::IdExhausted)?;
        self.model
            .register_series(id, kind, options, pane, position)?;
        self.kinds.insert(id, kind);
        let view = match kind {
            SeriesType::Line => SeriesPaneView::Line(Default::default()),
            SeriesType::Area => SeriesPaneView::Area(Default::default()),
            SeriesType::Bar => SeriesPaneView::Bars(Default::default()),
            SeriesType::Baseline => SeriesPaneView::Baseline(Default::default()),
            SeriesType::Candlestick => SeriesPaneView::Candlesticks(Default::default()),
            SeriesType::Histogram => SeriesPaneView::Histogram(Default::default()),
            _ => unreachable!(),
        };
        self.views[pane].push((id, view));
        self.revision += 1;
        // Establish DataLayer membership so update() also works before set_data().
        let update = self
            .layer
            .set_series_data(id, kind, vec![])
            .map_err(B::data_error)?;
        self.model.apply_data_update(update)?;
        Ok(id)
    }
    pub fn series_ids(&self) -> impl Iterator<Item = SeriesId> + '_ {
        self.kinds.keys().copied()
    }
    pub(super) fn kind(&self, id: SeriesId) -> Result<SeriesType, ChartError> {
        self.kinds
            .get(&id)
            .copied()
            .ok_or(ChartError::UnknownSeries(id))
    }
    /// Replace all data. Times must be strictly increasing; errors preserve data.
    pub fn set_data(
        &mut self,
        id: SeriesId,
        mut data: Vec<BuiltInSeriesDataItem<B::Item, M>>,
    ) -> Result<(), ChartError> {
        let kind = self.kind(id)?;
        let fixed = self.normalize_fixed_utc_data(&mut data)?;
        validate_data(
            self.model.time_scale().behavior(),
            kind,
            &data,
            true,
            &mut self.color_parser(),
            !fixed && self.model.time_scale().is_numeric(),
        )?;
        if !fixed {
            self.validate_numeric_data(id, &data, true, None)?;
        }
        if data.is_empty() {
            self.cancel_interaction();
        }
        let update = self
            .layer
            .set_series_data(id, kind, data)
            .map_err(B::data_error)?;
        self.model.apply_data_update(update)?;
        self.data_changed(id, super::DataChangeScope::Full);
        Ok(())
    }
    /// Replace the latest bar or append. Historical updates require an existing time.
    pub fn update_data(
        &mut self,
        id: SeriesId,
        mut item: BuiltInSeriesDataItem<B::Item, M>,
        historical: bool,
    ) -> Result<(), ChartError> {
        let fixed = self.normalize_fixed_utc_data(std::slice::from_mut(&mut item))?;
        validate_data(
            self.model.time_scale().behavior(),
            self.kind(id)?,
            std::slice::from_ref(&item),
            false,
            &mut self.color_parser(),
            !fixed && self.model.time_scale().is_numeric(),
        )?;
        if !fixed {
            self.validate_numeric_data(id, std::slice::from_ref(&item), false, None)?;
        }
        let threshold = self
            .model
            .series(id)
            .ok_or(ChartError::UnknownSeries(id))?
            .common_options()
            .conflation_threshold_factor;
        self.check_historical_conflation(id, historical, threshold)?;
        let update = self
            .layer
            .update_series_data(id, item, historical)
            .map_err(B::data_error)?;
        self.model.apply_data_update(update)?;
        self.data_changed(id, super::DataChangeScope::Update);
        Ok(())
    }
    fn normalize_fixed_utc_data(
        &self,
        data: &mut [BuiltInSeriesDataItem<B::Item, M>],
    ) -> Result<bool, ChartError> {
        let scale = self.model.time_scale();
        let Some(interval_ms) = scale.fixed_utc_interval_ms() else {
            return Ok(false);
        };
        let behavior = scale.behavior();
        for (index, item) in data.iter_mut().enumerate() {
            let time = behavior
                .to_internal(item.time())
                .map_err(B::conversion_error)?;
            let seconds = behavior
                .numeric_value(&time)
                .ok_or(ChartError::InvalidData { index })?;
            let millis = TimeScale::<B>::aligned_utc_millis(seconds, interval_ms)
                .ok_or(ChartError::InvalidData { index })?;
            *item.time_mut() = behavior
                .numeric_item(millis as f64 / 1000.0)
                .ok_or(ChartError::InvalidData { index })?;
        }
        Ok(true)
    }

    pub(super) fn check_historical_conflation(
        &self,
        id: SeriesId,
        historical: bool,
        threshold: Option<f64>,
    ) -> Result<(), ChartError> {
        if historical
            && self
                .model
                .time_scale()
                .effective_conflation_factor(threshold)
                > 1
        {
            return Err(ChartError::HistoricalUpdateWithConflation(id));
        }
        Ok(())
    }
    pub fn remove_series(&mut self, id: SeriesId) -> Result<(), ChartError> {
        self.kind(id)?;
        let pane = self
            .model
            .pane_for_series(id)
            .ok_or(ChartError::UnknownSeries(id))?;
        self.cancel_interaction();
        let update = self.layer.remove_series(id).map_err(B::data_error)?;
        self.model.remove_series(id, update)?;
        self.marker_orders
            .retain(|key, _| self.model.marker_collection(*key).is_some());
        self.kinds.remove(&id);
        self.up_down.retain(|_, controller| controller.series != id);
        self.primitives
            .retain(|a| a.owner != super::PrimitiveOwner::Series(id));
        for views in &mut self.views {
            views.retain(|(other, _)| *other != id);
        }
        if self.views.len() != self.model.panes().len() {
            self.removed_pane_views(pane);
        }
        self.revision += 1;
        Ok(())
    }
    pub fn replace_series_options(
        &mut self,
        id: SeriesId,
        options: SeriesOptionsMap,
    ) -> Result<(), ChartError> {
        self.kind(id)?;
        crate::model::series::validate_palette(&options, &mut self.color_parser())
            .map_err(|e| ChartError::Model(ChartModelError::Construction(e)))?;
        let target = self.model.preview_series_options(id, &options)?;
        let changed = self.model.preview_scale_assignment(id, &target)?;
        if changed {
            self.cancel_interaction();
        }
        self.model.replace_series_options(id, options)?;
        if changed {
            self.last_hit = None;
            self.last_primitive = None;
        }
        Ok(())
    }
    pub fn add_price_line(
        &mut self,
        series: SeriesId,
        options: super::PriceLineOptions,
    ) -> Result<super::PriceLineId, ChartError> {
        self.kind(series)?;
        Ok(self.model.add_price_line(series, options)?)
    }
    pub fn price_line_options(
        &self,
        line: super::PriceLineId,
    ) -> Result<super::PriceLineOptions, ChartError> {
        Ok(self.model.price_line_options(line)?)
    }
    pub fn replace_price_line_options(
        &mut self,
        line: super::PriceLineId,
        options: super::PriceLineOptions,
    ) -> Result<(), ChartError> {
        Ok(self.model.replace_price_line_options(line, options)?)
    }
    pub fn remove_price_line(&mut self, line: super::PriceLineId) -> Result<(), ChartError> {
        Ok(self.model.remove_price_line(line)?)
    }
    /// Resolver for chart-owned colors and application extension preparation.
    /// Its clones share callbacks/cache and may outlive this chart.
    pub fn color_parser(&self) -> crate::model::colors::ColorParser {
        self.model.color_parser()
    }

    pub fn add_pane(&mut self) -> usize {
        self.cancel_interaction();
        self.views.push(vec![]);
        self.primitive_panes.push(super::primitives::pane_id());
        self.revision += 1;
        self.model.add_pane()
    }
    pub fn apply_time_scale_options(
        &mut self,
        patch: crate::model::time_scale_options::HorzScaleOptionsPatch,
    ) {
        self.cancel_primitive_edit(super::PrimitiveEditCancelReason::ViewportChanged);
        self.model.apply_time_scale_options(&mut self.layer, patch);
    }
    /// Settle shared layout and geometry without converting glyphs. Primarily
    /// useful for hosts with their own frame conversion/inspection.
    pub fn prepare_snapshot(
        &mut self,
        size: iced::Size,
        ratio: f32,
        now: Instant,
    ) -> Result<MultiPaneChartFrameSnapshot, ChartError> {
        self.model.options_color_space()?;
        self.expire_up_down_markers(now);
        self.prepared_revision = None;
        self.precompute_conflation_step();
        self.check_primitive_edit(size, ratio);
        let series = self
            .views
            .iter()
            .map(|v| v.first().map(|(id, _)| *id))
            .collect();
        let mut primitive_output = vec![];
        let mut decorator =
            |model: &mut ChartModel<B, M>,
             axes: &mut [crate::model::axis_snapshots::AxisSnapshots]| {
                primitive_output = super::primitives::prepare_axes(
                    model,
                    axes,
                    &self.primitives,
                    &self.primitive_panes,
                    ratio,
                )?;
                Ok(())
            };
        self.owner
            .prepare_composed_decorated(
                &mut self.model,
                &mut self.controller,
                &mut self.views,
                &MultiPaneChartFrameInput {
                    series,
                    bounds: AxisBounds {
                        width: f64::from(size.width),
                        height: f64::from(size.height),
                    },
                    pixel_ratio: PixelRatio {
                        horizontal: ratio,
                        vertical: ratio,
                    },
                    background: self.background.clone(),
                },
                (&mut IcedAxisMeasurer { fonts: &self.fonts }, &mut decorator),
                now,
            )
            .map(|mut snapshot| {
                let origin = self.model.crosshair().origin();
                let time_primitives = primitive_output
                    .iter()
                    .flatten()
                    .filter(|a| matches!(a.owner, super::PrimitiveOwner::Series(_)))
                    .cloned()
                    .collect::<Vec<_>>();
                for (index, pane) in snapshot.panes.iter_mut().enumerate() {
                    pane.plot.marker_orders = self.marker_orders.clone();
                    pane.plot.primitives = primitive_output.get(index).cloned().unwrap_or_default();
                    if index == 0 {
                        pane.plot.time_primitives = time_primitives.clone();
                    }
                    pane.plot.prepare_hover(
                        origin
                            .filter(|o| o.pane == index)
                            .map(|o| iced::Point::new(o.point.x as f32, o.point.y as f32)),
                        self.hovered_series_on_top,
                    );
                }
                snapshot
            })
            .map_err(ChartError::Frame)
    }
    /// Prepare an immutable frame after a batch of updates. Failed preparation
    /// clears the displayed geometry instead of retaining a stale chart.
    pub fn prepare(
        &mut self,
        size: iced::Size,
        ratio: f32,
        now: Instant,
    ) -> Result<(), ChartError> {
        if self.size != size || self.ratio != ratio {
            self.cancel_viewport_interaction();
        }
        self.size = size;
        self.ratio = ratio;
        let result = self
            .prepare_snapshot(size, ratio, now)
            .and_then(|snapshot| {
                self.hover_color = crate::ui::line_chart::color_with_parser(
                    &self.separator_hover,
                    &self.color_parser(),
                )
                .map_err(|error| ChartError::Frame(ChartFrameError::Plot(error)))?;
                let mut frame = IcedMultiPaneChartFrame::from_snapshot_with_colors(
                    snapshot,
                    &self.fonts,
                    &self.separator,
                    &self.color_parser(),
                )
                .map_err(ChartError::Frame)?;
                let (enabled, text_color) = self.model.attribution_options();
                if enabled
                    && let Some((pane, owner)) = frame.panes.last().zip(self.primitive_panes.last())
                {
                    frame.attribution =
                        crate::renderers::attribution_logo_renderer::AttributionLogo::prepare(
                            pane.layout.plot,
                            *owner,
                            text_color,
                            self.frame.attribution.as_ref(),
                            &self.color_parser(),
                        )
                        .map_err(|_| {
                            ChartError::Model(ChartModelError::InvalidChartOptions("color"))
                        })?;
                }
                Ok(frame)
            });
        match result {
            Ok(frame) => {
                let axis_size = if self.model.time_scale().options().visible {
                    frame.layout.chart.time_axis.size
                } else {
                    AxisBounds::default()
                };
                let changed = self.last_axis_size.replace(axis_size) != Some(axis_size);
                if changed && self.event_interests.horizontal_axis_size {
                    self.push_event(super::ChartEvent::HorizontalAxisSizeChanged {
                        width: axis_size.width,
                        height: axis_size.height,
                    });
                }
                self.frame = frame;
                self.displayed_frame_valid = true;
                self.prepared_revision = Some(self.revision);
                Ok(())
            }
            Err(error) => {
                self.cancel_primitive_edit(super::PrimitiveEditCancelReason::ViewportChanged);
                self.last_hit = None;
                self.last_primitive = None;
                self.frame = Default::default();
                self.displayed_frame_valid = false;
                let mut pane = IcedChartFrame::default();
                pane.layout.available = AxisBounds {
                    width: f64::from(size.width),
                    height: f64::from(size.height),
                };
                self.frame.panes.push(pane);
                Err(error)
            }
        }
    }
    pub(crate) fn frame_for_pane(&self, pane: usize) -> Option<&IcedChartFrame> {
        self.frame.panes.get(pane)
    }
    pub fn frame(&self) -> &IcedChartFrame {
        self.frame.panes.first().unwrap_or(&self.empty_frame)
    }
    /// Source default is enabled. Changes drawing order without changing selection order.
    pub fn set_hovered_series_on_top(&mut self, enabled: bool) {
        self.hovered_series_on_top = enabled;
        for pane in &mut self.frame.panes {
            pane.plot.hovered_series_on_top = enabled;
        }
        self.revision = self.revision.wrapping_add(1);
    }
    pub fn hovered_series_on_top(&self) -> bool {
        self.hovered_series_on_top
    }
    pub fn hit_test(&self, pane: usize, point: iced::Point) -> Option<super::ChartHit> {
        self.frame.panes.get(pane)?.plot.hit_test(point)
    }
    pub fn marker_hit(&self, pane: usize, point: iced::Point) -> Option<super::MarkerHit> {
        self.frame.panes.get(pane)?.plot.marker_hit(point)
    }
    pub fn multi_frame(&self) -> Option<&IcedMultiPaneChartFrame> {
        (self.frame.panes.len() > 1).then_some(&self.frame)
    }
    pub fn is_animating(&self) -> bool {
        self.has_other_animation_work()
            || self
                .frame
                .panes
                .iter()
                .any(|p| p.plot.last_price_animations.iter().any(|a| a.active))
    }
    pub(super) fn sample_price_animation_tick(&mut self, now: Instant) -> bool {
        if self.prepared_revision != Some(self.revision)
            || self.model.has_pending_invalidation()
            || self.has_other_animation_work()
        {
            return false;
        }
        for pane in &mut self.frame.panes {
            pane.plot.sample_last_price_animations(now);
        }
        true
    }
    pub(super) fn crosshair_selection(&self) -> Option<crate::ui::primitive_hit_testing::PaneHit> {
        self.model.crosshair().origin().and_then(|o| {
            self.frame_for_pane(o.pane)?
                .plot
                .selection(iced::Point::new(o.point.x as f32, o.point.y as f32))
        })
    }
    fn has_other_animation_work(&self) -> bool {
        use crate::ui::primitive_hit_testing::PaneHit;
        let changed = match self.crosshair_selection() {
            Some(PaneHit::BuiltIn(h, _)) => {
                self.last_hit.as_ref() != Some(&h) || self.last_primitive.is_some()
            }
            Some(PaneHit::Primitive(h)) => {
                self.last_primitive.as_ref() != Some(&h) || self.last_hit.is_some()
            }
            None => self.last_hit.is_some() || self.last_primitive.is_some(),
        };
        self.controller.is_active()
            || changed
            || self.pending_edit_cancellation
            || self.has_pending_conflation()
    }
    pub fn fit_content(&mut self) {
        self.cancel_viewport_interaction();
        self.model.fit_content();
    }
    pub fn set_logical_range(&mut self, range: crate::model::time_data::LogicalRange) {
        self.cancel_viewport_interaction();
        if let Some(interval_ms) = self.model.time_scale().fixed_utc_interval_ms() {
            let interval = f64::from(interval_ms) / 1000.0;
            self.model
                .set_numeric_range(range.from.value() * interval, range.to.value() * interval);
        } else {
            self.model.set_logical_range(range);
        }
    }
    pub fn set_right_offset(&mut self, offset: f64) {
        self.cancel_viewport_interaction();
        self.model.set_right_offset(offset);
    }
    pub fn scroll_to_offset_animated(&mut self, offset: f64, duration: std::time::Duration) {
        self.cancel_viewport_interaction();
        self.model.scroll_to_offset_animated(offset, duration);
    }
    pub fn stop_time_scale_animation(&mut self) {
        self.controller.cancel();
        self.kinetic = None;
        self.model.stop_time_scale_animation();
    }
    pub fn set_pane_stretch_factor(&mut self, pane: usize, factor: f64) -> Result<(), ChartError> {
        if !factor.is_finite() || factor <= 0. {
            return Err(crate::model::chart_model::ChartModelError::InvalidDimensions.into());
        }
        if pane >= self.model.panes().len() {
            return Err(crate::model::chart_model::ChartModelError::InvalidPane(pane).into());
        }
        self.cancel_viewport_interaction();
        self.model
            .set_pane_stretch_factor(pane, factor)
            .map_err(Into::into)
    }
    pub fn set_preserve_empty_pane(
        &mut self,
        pane: usize,
        preserve: bool,
    ) -> Result<(), ChartError> {
        self.model
            .set_preserve_empty_pane(pane, preserve)
            .map_err(Into::into)
    }
    pub fn apply_price_axis_options(
        &mut self,
        pane: usize,
        side: crate::model::axis_snapshots::PriceAxisSide,
        patch: crate::model::price_scale::PriceScaleOptionsPatch,
    ) -> Result<(), ChartError> {
        use crate::model::axis_snapshots::{PriceAxisOptionsError, PriceAxisSide};
        if pane >= self.model.panes().len() {
            return Err(ChartError::PriceAxis(PriceAxisOptionsError::InvalidPane(
                pane,
            )));
        }
        let scale = match side {
            PriceAxisSide::Left => PriceScalePosition::Left,
            PriceAxisSide::Right => PriceScalePosition::Right,
        };
        self.apply_price_scale_options(pane, &scale, patch)
    }

    pub fn set_crosshair_options(
        &mut self,
        options: crate::model::crosshair::CrosshairOptions,
    ) -> Result<(), ChartError> {
        self.model
            .set_crosshair_options(options)
            .map_err(Into::into)
    }
}

// Validate the entire replacement before DataLayer removes previous memberships.
fn validate_data<B: ChartBehavior, M: Clone>(
    behavior: &B,
    kind: SeriesType,
    data: &[BuiltInSeriesDataItem<B::Item, M>],
    ordered: bool,
    parser: &mut crate::model::colors::ColorParser,
    numeric: bool,
) -> Result<(), ChartError> {
    if data.is_empty() {
        return Ok(());
    }
    let mut converter = behavior
        .validation_converter(data)
        .map_err(B::conversion_error)?;
    let mut previous = None;
    for (index, item) in data.iter().enumerate() {
        let time = crate::model::ihorz_scale_behavior::HorzScaleItemConverter::convert(
            &mut converter,
            item.time(),
        )
        .map_err(B::conversion_error)?;
        let timestamp = behavior.key(&time);
        if ordered && previous.as_ref().is_some_and(|p| &timestamp <= p) {
            return Err(ChartError::UnorderedData { index });
        }
        previous = Some(timestamp);
        let row = create_builtin_plot_row(
            kind,
            time,
            TimePointIndex::default(),
            item.clone(),
            item.time().clone(),
        )
        .map_err(|e| ChartError::Data(DataLayerError::PlotRow(e)))?;
        if let crate::model::series_data::SeriesDataRow::Value(row) = &row {
            use crate::model::series_data::SeriesPlotRow;
            let colors = match row {
                SeriesPlotRow::Line(r) => [r.color.as_ref(), None, None, None, None, None],
                SeriesPlotRow::Histogram(r) => [r.color.as_ref(), None, None, None, None, None],
                SeriesPlotRow::Bar(r) => [r.color.as_ref(), None, None, None, None, None],
                SeriesPlotRow::Candlestick(r) => [
                    r.color.as_ref(),
                    r.border_color.as_ref(),
                    r.wick_color.as_ref(),
                    None,
                    None,
                    None,
                ],
                SeriesPlotRow::Area(r) => [
                    r.line_color.as_ref(),
                    r.top_color.as_ref(),
                    r.bottom_color.as_ref(),
                    None,
                    None,
                    None,
                ],
                SeriesPlotRow::Baseline(r) => [
                    r.top_fill_color1.as_ref(),
                    r.top_fill_color2.as_ref(),
                    r.top_line_color.as_ref(),
                    r.bottom_fill_color1.as_ref(),
                    r.bottom_fill_color2.as_ref(),
                    r.bottom_line_color.as_ref(),
                ],
                _ => [None; 6],
            };
            if colors
                .into_iter()
                .flatten()
                .any(|c| parser.parse_color(c).is_err())
            {
                return Err(ChartError::InvalidData { index });
            }
        }
        if row.values().is_some_and(|values| {
            values
                .iter()
                .any(|v| !v.is_finite() || (!numeric && v.abs() > 90_071_992_547_409.9))
        }) {
            return Err(ChartError::InvalidData { index });
        }
    }
    Ok(())
}
