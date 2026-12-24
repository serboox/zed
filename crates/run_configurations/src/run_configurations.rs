pub mod configurations_file;
pub mod configurations_store;
pub mod configurations_toolbar;
pub mod configurations_view;
pub mod debugging;
pub mod entry_points;
pub mod goroutines;
pub mod over_ssh;
pub mod process_metrics;
pub mod remote_metrics;
pub mod run_configurations_settings;
pub mod run_instances;
pub mod run_metrics_modal;
pub mod run_metrics_status_item;
mod search_source;
pub mod templates;
pub mod ways_to_run_modal;

use gpui::App;

// The two actions live in `zed_actions` so the editor can dispatch one of them
// without depending on this crate.
pub use zed_actions::run_configurations::{
    CreateFromEntryPoint, EntryPointOffer, OpenRunConfigurations, RunFromEntryPoint,
};

pub fn init(cx: &mut App) {
    configurations_view::init(cx);
    run_instances::ask_before_ending_what_runs(cx);
    search_source::init(cx);
}
