mod code_generator;
mod environment_diff_view;
mod environment_editor;
mod environment_picker;
mod export;
mod full_export;
mod grpc_view;
pub mod headless_send;
mod history_view;
mod import;
mod laying_a_body_out;
mod panel;
mod redirect_capture;
mod request_view;
mod response_dock;
mod response_view;
mod routes;
mod runner;
mod runner_view;
mod saving;
mod search_source;
mod store;
mod text_prompt_modal;

pub use code_generator::Snippet;
pub use panel::ApiClientPanel;
pub use response_dock::{ResponseDockPanel, focus_response_tab};
pub use store::{ApiClientStore, GlobalApiClientStore};

use gpui::App;

pub fn init(cx: &mut App) {
    panel::init(cx);
    search_source::init(cx);
    routes::init(cx);
}
