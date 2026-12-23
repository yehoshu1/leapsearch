//! Tray/status-item integration.
//!
//! Tray support is best-effort: when the desktop has no StatusNotifierItem
//! host, the app reports the failure instead of hiding with no way back.
//! Runtime UI settings (`show_tray_icon`, `single_click_tray`,
//! `new_window_from_tray`, `run_in_background`) control installation, primary
//! click behavior, the tray menu action, and close-to-background behavior.

use std::sync::{Arc, Mutex};

use leapsearch_app::config::AppConfig;
use rune::{AppHandle, Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};

use crate::app::SearchState;
use crate::commands::CommandId;

/// Policy derived from the persisted UI settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayPolicy {
    /// Install/show the tray icon when a host is available.
    pub show_icon: bool,
    /// A primary click toggles window visibility instead of only showing it.
    pub single_click_toggle: bool,
    /// Tray activation/menu "open" creates a new search window.
    pub new_window: bool,
    /// Keep running in the background when the window is closed.
    pub run_in_background: bool,
}

impl TrayPolicy {
    /// Builds the tray policy from persisted UI settings.
    #[must_use]
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            show_icon: config.ui.show_tray_icon,
            single_click_toggle: config.ui.single_click_tray,
            new_window: config.ui.new_window_from_tray,
            run_in_background: config.ui.run_in_background,
        }
    }
}

/// Resolved tray action from an activation token or menu selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    /// Show/focus the existing window.
    Open,
    /// Hide the currently visible window.
    Hide,
    /// Open a new search window.
    NewWindow,
    /// Request a background rescan.
    Rescan,
    /// Open Options.
    Settings,
    /// Quit the application.
    Quit,
    /// Event has no configured action.
    Ignore,
}

/// What closing the main window should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseAction {
    /// Keep running hidden in the tray.
    Hide,
    /// Quit the process.
    Quit,
}

fn primary_action(policy: TrayPolicy, visible: bool) -> TrayAction {
    if policy.new_window {
        TrayAction::NewWindow
    } else if policy.single_click_toggle && visible {
        TrayAction::Hide
    } else {
        TrayAction::Open
    }
}

/// Maps a tray event to a deterministic action using current settings and
/// window visibility. Kept pure so headless tests can cover every policy.
#[must_use]
pub fn resolve_event(policy: TrayPolicy, visible: bool, event: &TrayEvent) -> TrayAction {
    match event {
        TrayEvent::Activate { .. } => primary_action(policy, visible),
        TrayEvent::Menu(id) => match id.as_str() {
            "open" => primary_action(policy, visible),
            "new" => TrayAction::NewWindow,
            "rescan" => TrayAction::Rescan,
            "settings" => TrayAction::Settings,
            "quit" => TrayAction::Quit,
            _ => TrayAction::Ignore,
        },
        _ => TrayAction::Ignore,
    }
}

/// Decides whether closing the window hides in the background or quits.
#[must_use]
pub fn resolve_close(policy: TrayPolicy, tray_available: bool) -> CloseAction {
    if tray_available && policy.show_icon && policy.run_in_background {
        CloseAction::Hide
    } else {
        CloseAction::Quit
    }
}

/// Visible tray menu entries for a policy as `(id, label)` pairs.
#[must_use]
pub fn menu_entries(policy: TrayPolicy) -> Vec<(&'static str, &'static str)> {
    let open_label = if policy.new_window {
        "New Search Window"
    } else if policy.single_click_toggle {
        "Toggle LeapSearch"
    } else {
        "Show LeapSearch"
    };
    let mut entries = vec![("open", open_label)];
    if !policy.new_window {
        entries.push(("new", "New Search Window"));
    }
    entries.push(("rescan", "Rescan all roots"));
    entries.push(("settings", "Settings…"));
    entries
}

fn menu_items(policy: TrayPolicy) -> Vec<TrayItem> {
    let mut items: Vec<TrayItem> = menu_entries(policy)
        .into_iter()
        .map(|(id, label)| TrayItem::action(id, label))
        .collect();
    items.push(TrayItem::Separator);
    items.push(TrayItem::action("quit", "Quit"));
    items
}

fn tooltip_for(policy: TrayPolicy) -> &'static str {
    if policy.new_window {
        "LeapSearch — new search window"
    } else if policy.single_click_toggle {
        "LeapSearch — click to show/hide"
    } else {
        "LeapSearch"
    }
}

struct TrayRuntime {
    tray: Option<Tray>,
    policy: Arc<Mutex<TrayPolicy>>,
    allowed: bool,
    unavailable: bool,
}

static RUNTIME: Mutex<Option<TrayRuntime>> = Mutex::new(None);

fn create_tray(
    handle: AppHandle<SearchState>,
    policy: Arc<Mutex<TrayPolicy>>,
) -> Result<Tray, rune::TrayError> {
    let initial = *policy
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let spec = TraySpec::new("dev.leapsearch", "LeapSearch", icon())
        .tooltip(tooltip_for(initial))
        .menu(menu_items(initial));
    Tray::new(spec, move |event| {
        let current = *policy
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let visible = handle.is_visible() && handle.is_minimized() != Some(true);
        let action = resolve_event(current, visible, &event);
        match action {
            TrayAction::Open => handle.open(),
            TrayAction::Hide => handle.hide(),
            TrayAction::NewWindow => {
                handle.update(|s: &mut SearchState, _tx| {
                    s.invoke_command(CommandId::NewWindow);
                });
            }
            TrayAction::Rescan => {
                handle.update(|s: &mut SearchState, _tx| s.rescan_from_tray());
            }
            TrayAction::Settings => {
                handle.update(|s: &mut SearchState, _tx| s.open_settings_from_tray());
                handle.open();
            }
            TrayAction::Quit => handle.quit(),
            TrayAction::Ignore => {}
        }
    })
}

/// Installs or updates the tray icon for the running app according to policy.
///
/// Returns `true` when a tray icon is currently installed. The tray stays alive
/// in a process-wide slot; disabling `show_tray_icon` drops it, and re-enabling
/// creates a fresh icon. Tests drive [`resolve_event`]/[`resolve_close`]
/// directly without touching D-Bus.
pub fn configure(handle: AppHandle<SearchState>, policy: TrayPolicy, allowed: bool) -> bool {
    let mut guard = RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let runtime = guard.get_or_insert_with(|| TrayRuntime {
        tray: None,
        policy: Arc::new(Mutex::new(policy)),
        allowed,
        unavailable: false,
    });
    *runtime
        .policy
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = policy;
    runtime.allowed = allowed;
    let should_show = allowed && policy.show_icon;
    if !should_show {
        let old = runtime.tray.take();
        drop(guard);
        drop(old);
        return false;
    }
    if runtime.tray.is_some() {
        runtime.unavailable = false;
        if let Some(tray) = &runtime.tray {
            tray.set_menu(menu_items(policy));
            tray.set_tooltip(tooltip_for(policy));
        }
        return true;
    }
    let policy_arc = Arc::clone(&runtime.policy);
    // Release the runtime lock while creating the tray so hosts that emit
    // initial events during registration cannot re-enter this module.
    drop(guard);
    let created = create_tray(handle, policy_arc.clone());
    let mut guard = RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(runtime) = guard.as_mut() else {
        return false;
    };
    let desired = runtime.allowed
        && runtime
            .policy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .show_icon;
    match created {
        Ok(tray) if desired && runtime.tray.is_none() => {
            runtime.tray = Some(tray);
            runtime.unavailable = false;
            true
        }
        Ok(_) => false,
        Err(err) => {
            eprintln!("leapsearch: tray unavailable ({err}); window close will quit");
            runtime.unavailable = true;
            runtime.tray.is_some()
        }
    }
}

/// Updates tray policy using the process's already-established allowed state
/// (`false` only when started with `--no-tray`).
pub fn update(handle: AppHandle<SearchState>, policy: TrayPolicy) -> bool {
    let allowed = RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|runtime| runtime.allowed);
    configure(handle, policy, allowed)
}

/// Whether a tray icon is currently installed by this process.
#[must_use]
pub fn installed() -> bool {
    RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|runtime| runtime.tray.is_some())
}

/// Whether tray integration is available in the running process (not started
/// with `--no-tray`, and creation has not failed).
#[must_use]
pub fn available() -> bool {
    RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .is_some_and(|runtime| runtime.allowed && !runtime.unavailable)
}

fn icon() -> TrayIcon {
    TrayIcon::from_png(crate::branding::TRAY_LOGO_PNG)
        .unwrap_or_else(|_| TrayIcon::rgba(1, 1, vec![0, 0, 0, 0]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_policy_tracks_ui_settings_and_events() {
        let mut config = AppConfig::default_with_home(b"/home/test").unwrap();
        let default = TrayPolicy::from_config(&config);
        assert_eq!(
            default,
            TrayPolicy {
                show_icon: true,
                single_click_toggle: false,
                new_window: false,
                run_in_background: true,
            }
        );
        assert_eq!(resolve_close(default, true), CloseAction::Hide);
        assert_eq!(resolve_close(default, false), CloseAction::Quit);

        // Default activation always shows/focuses and does not toggle away.
        assert_eq!(
            resolve_event(default, true, &TrayEvent::Activate { token: None }),
            TrayAction::Open
        );
        assert_eq!(
            resolve_event(default, false, &TrayEvent::Activate { token: None }),
            TrayAction::Open
        );

        // Single-click tray toggles visibility.
        config.ui.single_click_tray = true;
        let single = TrayPolicy::from_config(&config);
        assert!(single.single_click_toggle);
        assert_eq!(
            resolve_event(single, true, &TrayEvent::Activate { token: None }),
            TrayAction::Hide
        );
        assert_eq!(
            resolve_event(single, false, &TrayEvent::Activate { token: None }),
            TrayAction::Open
        );

        // New window from tray takes precedence for activation and open menu item.
        config.ui.new_window_from_tray = true;
        let new_window = TrayPolicy::from_config(&config);
        assert!(new_window.new_window);
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Activate { token: None }),
            TrayAction::NewWindow
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Menu("open".to_owned())),
            TrayAction::NewWindow
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Menu("new".to_owned())),
            TrayAction::NewWindow
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Menu("rescan".to_owned())),
            TrayAction::Rescan
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Menu("settings".to_owned())),
            TrayAction::Settings
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Menu("quit".to_owned())),
            TrayAction::Quit
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::Menu("unknown".to_owned())),
            TrayAction::Ignore
        );
        assert_eq!(
            resolve_event(new_window, true, &TrayEvent::MenuOpened),
            TrayAction::Ignore
        );

        // Menu entries adapt labels/actions to new-window policy.
        let default_ids: Vec<&str> = menu_entries(default).into_iter().map(|e| e.0).collect();
        assert_eq!(default_ids, vec!["open", "new", "rescan", "settings"]);
        let new_entries = menu_entries(new_window);
        assert!(
            new_entries
                .iter()
                .any(|(id, label)| *id == "open" && *label == "New Search Window")
        );
        assert!(!new_entries.iter().any(|(id, _)| *id == "new"));

        // Background retention and show-icon gate close-to-hide.
        config.ui.run_in_background = false;
        let no_background = TrayPolicy::from_config(&config);
        assert!(!no_background.run_in_background);
        assert_eq!(resolve_close(no_background, true), CloseAction::Quit);
        config.ui.run_in_background = true;
        config.ui.show_tray_icon = false;
        let hidden_tray = TrayPolicy::from_config(&config);
        assert!(!hidden_tray.show_icon);
        assert_eq!(resolve_close(hidden_tray, true), CloseAction::Quit);
    }
}
