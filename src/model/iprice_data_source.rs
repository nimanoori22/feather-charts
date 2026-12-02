use crate::model::{autoscale_info_impl::AutoscaleInfoImpl, time_data::TimePointIndex};
use crate::model::{
    data_source::PriceScaleHandle, idata_source::IDataSource, text_width_cache::TextMeasurer,
};
/// Narrow, synchronous source contract required by `PriceScale`.
pub trait PriceScaleDataSource {
    fn z_order(&self) -> i32;
    fn set_z_order(&mut self, z_order: i32);
    fn visible(&self) -> bool;
    fn first_value(&self) -> Option<FirstValue>;
    fn has_data(&self) -> bool {
        self.first_value().is_some()
    }
    /// Formats through the owning source without exposing a borrowed formatter.
    /// This permits Pane-owned adapters to borrow a Series through `RefCell`.
    fn format_price(&self, price: f64) -> String;
    /// Returns one tick label per value. Existing scalar-only sources keep their fallback.
    fn format_tickmarks(&self, prices: &[f64]) -> Vec<String> {
        prices
            .iter()
            .map(|&price| self.format_price(price))
            .collect()
    }
    fn base(&self) -> f64;
    fn autoscale_info(
        &self,
        start: TimePointIndex,
        end: TimePointIndex,
    ) -> Option<AutoscaleInfoImpl>;
    fn update_all_views(&mut self);
    /// Pane-owned adapters rebind this snapshot when their series changes pane.
    fn rebind_visible_range(
        &mut self,
        _visible: crate::model::price_scale_visible_range::PriceScaleVisibleRange,
    ) {
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstValue {
    pub value: f64,
    pub time_point: TimePointIndex,
}

pub trait IPriceDataSource<Target: TextMeasurer>:
    IDataSource<Target> + PriceScaleDataSource
{
    fn price_line_color(&self, last_bar_color: &str) -> String;
    fn model_id(&self) -> &str;
    fn attached_price_scale(&self) -> Option<PriceScaleHandle> {
        self.price_scale()
    }
}
