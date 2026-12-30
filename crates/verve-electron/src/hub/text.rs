//! The text measurer the app's pages are laid out with.

use std::sync::Arc;

use verve_layout::{
    FaceDescriptors, FontKey, FontMetrics, FontRequest, HeadlessMeasurer, ShapedRun, TextMeasurer,
};

use std::sync::atomic::Ordering;

use super::{Hub, lock};

impl Hub {
    /// Sets the measurer every page made from now on lays its text out with: the shell's, over
    /// its text system. It has to be set before any page is made: a page laid out with the
    /// headless measurer has font keys no window's text system knows, and drawing them would
    /// index past its fonts on the GPUI thread.
    ///
    /// # Panics
    ///
    /// When a page has already been made.
    pub fn set_text_measurer(&self, measurer: Arc<dyn TextMeasurer>) {
        assert!(
            !self.measurer_taken.load(Ordering::Acquire),
            "the text measurer is set before the first page is made"
        );
        *lock(&self.measurer) = Some(measurer);
    }

    /// The measurer for a new page: the shell's, or the headless one when there is no shell. A
    /// page the app's script makes while the shell starts waits for the shell to set its own.
    pub(crate) fn text_measurer(&self) -> Arc<dyn TextMeasurer> {
        drop(self.wait_for_shell());
        self.measurer_taken.store(true, Ordering::Release);
        lock(&self.measurer)
            .clone()
            .unwrap_or_else(|| Arc::new(ElectronHeadless))
    }
}

/// Electron 无窗口时沿用等宽字形，按默认 Arial 的 13⅓px 字号、15px 行框
/// 估算垂直度量，让表单控件和同字体的行内文本使用同一条基线。
struct ElectronHeadless;

impl TextMeasurer for ElectronHeadless {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self
    }

    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        HeadlessMeasurer.resolve(families, request)
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        let mut metrics = HeadlessMeasurer.metrics(font, size);
        metrics.ascent *= 1.125;
        metrics.descent *= 1.125;
        metrics
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        HeadlessMeasurer.shape(text, font, size)
    }

    fn add_face(&self, family: &str, face: &FaceDescriptors, bytes: Arc<[u8]>) -> bool {
        HeadlessMeasurer.add_face(family, face, bytes)
    }
}
