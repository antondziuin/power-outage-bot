//! FSM, command routing, 10-step setup wizard, manage/settings UI, post appearance,
//! template editor grants, and WebApp integration.
//!
//! Owned exclusively by helper `bot-fsm`.

pub mod commands;
pub mod helpers;
pub mod manage;
pub mod navigation;
pub mod post_appearance;
mod schedule_view;
pub mod setup_wizard;
pub mod template_editor;
pub mod webapp;

#[cfg(test)]
mod tests;

pub use commands::{handle_private_command, send_help, send_status};
pub use manage::handle_manage_callback;
pub use navigation::{
    build_main_menu_buttons, close_setup_session, navigate_to_manage_list, navigate_to_settings,
    return_to_main_menu, send_main_menu,
};
pub use post_appearance::{has_post_appearance_changed, normalize_post_appearance_settings};
pub use setup_wizard::{
    continue_shared_bind_session, handle_channel_link_code, handle_setup_callback,
    handle_setup_message, start_setup,
};
pub use webapp::{
    get_mini_app_aware_poll_timeout, handle_webapp_data_message, process_pending_webapp_submissions,
};
