//! Desktop portal integration (optional global shortcut, file manager).
//!
//! Global shortcuts are best-effort: on Wayland they use the desktop
//! GlobalShortcuts portal (which may ask for permission), on X11 an X grab.
//! When the session does not support them the failure is reported to stderr
//! and the app keeps running. File actions live in `actions.rs` and never
//! interpolate paths into a shell command.

use rune::{AppHandle, Shortcut, ShortcutId};

use crate::app::SearchState;
use crate::commands::CommandId;

/// Default accelerator used when the user opts into a global shortcut.
pub const DEFAULT_GLOBAL_SHORTCUT: &str = "ctrl+alt+space";

/// Attempts to register a global shortcut that shows/activates leapsearch.
///
/// Returns `true` when the desktop accepted the registration. The desktop may
/// bind a different chord on Wayland (portal consent); the returned diagnostic
/// is reported to the caller for logging.
pub fn install_global_shortcut(
    handle: AppHandle<SearchState>,
    accelerator: &str,
) -> Result<(), String> {
    let shortcut: Shortcut = accelerator
        .parse()
        .map_err(|err| format!("invalid global shortcut {accelerator:?}: {err}"))?;
    let show_handle = handle.clone();
    handle
        .register_shortcut_named(
            shortcut,
            "show-leapsearch",
            "Show LeapSearch window",
            move |_state: &mut SearchState, _tx| {
                show_handle.open();
            },
        )
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// Registers a user-configured app command as a global shortcut.
///
/// The binding runs through the same command registry as menus/shortcuts, so
/// global and app-scoped behaviour never diverge. Failure is reported to the
/// caller (Wayland portal may deny or ask for consent).
pub fn register_global_command(
    handle: AppHandle<SearchState>,
    accelerator: &str,
    command: CommandId,
) -> Result<ShortcutId, String> {
    let shortcut: Shortcut = accelerator
        .parse()
        .map_err(|err| format!("invalid global shortcut {accelerator:?}: {err}"))?;
    let name = format!("leapsearch-{}", command.id());
    let description = format!("LeapSearch: {}", command.help());
    handle
        .register_shortcut_named(
            shortcut,
            name,
            description,
            move |state: &mut SearchState, _tx| {
                state.invoke_command(command);
            },
        )
        .map_err(|err| err.to_string())
}
