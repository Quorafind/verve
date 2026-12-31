/// Execution phase of a browser tab isolate, used for zero-cost lock-free watchdog attribution.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum Phase {
    Idle = 0,
    /// Executing JS timers, workers, or microtasks.
    JsTimer = 1,
    /// Pumping DOM/script loads (network response + script compilation/evaluation).
    JsLoad = 2,
    /// Running `Document::frame` (CSS animations, `requestAnimationFrame`, layout observers).
    Frame = 3,
    /// Dispatching user input (`click`, `keydown`, `wheel`, `drag`) and JS event handlers.
    Input = 4,
    /// Computing styles, box layout, display list, or image synchronization.
    BrowserLayout = 5,
    /// Pumping native media decoding / MSE commands.
    BrowserMedia = 6,
    /// Running GC sweep, detached-DOM reclamation, or background hibernation.
    BrowserSweep = 7,
    /// Publishing a rendered frame / syncing images & canvases to the UI shell.
    BrowserPublish = 8,
}

impl Phase {
    /// Stable machine-readable phase identifier written into JSONL diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::JsTimer => "js::timers_and_microtasks",
            Self::JsLoad => "dom::pump_loads",
            Self::Frame => "dom::frame_or_animation",
            Self::Input => "dom::input_dispatch",
            Self::BrowserLayout => "browser::layout",
            Self::BrowserMedia => "browser::media",
            Self::BrowserSweep => "browser::gc_sweep",
            Self::BrowserPublish => "browser::publish",
        }
    }
}
