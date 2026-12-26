//! Consolidated CSS cascade, values, variables, layers, animations, and restyle oracle tests.

mod common;

#[path = "css/cascade_bench.rs"]
mod cascade_bench;
#[path = "css/computed_cache.rs"]
mod computed_cache;
#[path = "css/css_animation.rs"]
mod css_animation;
#[path = "css/css_app_region.rs"]
mod css_app_region;
#[path = "css/css_layers.rs"]
mod css_layers;
#[path = "css/css_logical.rs"]
mod css_logical;
#[path = "css/css_marker.rs"]
mod css_marker;
#[path = "css/css_pseudo.rs"]
mod css_pseudo;
#[path = "css/css_values.rs"]
mod css_values;
#[path = "css/css_variables.rs"]
mod css_variables;
#[path = "css/defined.rs"]
mod defined;
#[path = "css/fonts.rs"]
mod fonts;
#[path = "css/matrix.rs"]
mod matrix;
#[path = "css/option_disabled.rs"]
mod option_disabled;
#[path = "css/perf_cd_bench.rs"]
mod perf_cd_bench;
#[path = "css/restyle_oracle.rs"]
mod restyle_oracle;
#[path = "css/restyle_oracle_siblings.rs"]
mod restyle_oracle_siblings;
#[path = "css/styles.rs"]
mod styles;
#[path = "css/web_animations.rs"]
mod web_animations;
