//! macOS system menu bar. All actions use the same menu dispatch as the egui host.
use muda::accelerator::Accelerator;
use muda::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use soundcraft_ui_egui::{SoundApp, menus, shortcuts};
use std::sync::mpsc::{Receiver, channel};

struct Entry {
    item: CheckMenuItem,
    command: Option<String>,
    /// The shortcut the menu shows as the item's key equivalent (`accelerator`).
    shortcut: Option<&'static str>,
    path: String,
    enabled: bool,
    checked: bool,
}

pub struct NativeMenu {
    menu: Menu,
    entries: Vec<Entry>,
    events: Receiver<MenuEvent>,
    /// When `sync` last walked the entries; see `SYNC_EVERY`.
    last_sync: Option<std::time::Instant>,
}

/// `sync` walks every menu leaf (~500), so it runs a few times a second rather than every frame,
/// and right after a menu click.
const SYNC_EVERY: std::time::Duration = std::time::Duration::from_millis(250);

impl NativeMenu {
    /// Called on the UI thread after eframe has created NSApplication.
    pub fn new(app: &SoundApp, ctx: &egui::Context) -> muda::Result<Self> {
        let menu = Menu::new();
        let (tx, events) = channel();
        let mut native = Self { menu, entries: Vec::new(), events, last_sync: None };
        let app_menu = Submenu::new("SoundCraft", true);
        native.add_item(app, &app_menu, "About SoundCraft", "", Some("window.about".into()))?;
        native.add_item(app, &app_menu, "Preferences...", "", Some("setup.preferences".into()))?;
        native.add_item(app, &app_menu, "Session Info", "", Some("window.session_info".into()))?;
        native.add_item(app, &app_menu, "Session Audio Health", "", Some("window.audio_health".into()))?;
        app_menu.append(&PredefinedMenuItem::separator())?;
        app_menu.append(&PredefinedMenuItem::services(None))?;
        app_menu.append(&PredefinedMenuItem::separator())?;
        // muda's own Hide items take ⌘H and ⌥⌘H, which are Heal Separation and Copy to Send.
        app_menu.append(&MenuItem::with_id("hide", "Hide SoundCraft", true, None))?;
        app_menu.append(&MenuItem::with_id("hide_others", "Hide Others", true, None))?;
        app_menu.append(&PredefinedMenuItem::show_all(None))?;
        app_menu.append(&PredefinedMenuItem::separator())?;
        native.add_item(app, &app_menu, "Quit SoundCraft", "", Some("app.quit".into()))?;
        native.menu.append(&app_menu)?;
        let aliases = menus::ui_aliases();
        for root in menus::tree() {
            let submenu = native.add_branch(app, &root, &aliases)?;
            native.menu.append(&submenu)?;
        }
        native.menu.init_for_nsapp();
        let ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event| {
            if tx.send(event).is_ok() {
                ctx.request_repaint();
            }
        }));
        Ok(native)
    }

    fn add_branch(&mut self, app: &SoundApp, node: &menus::MenuNode, aliases: &[(&str, &str)]) -> muda::Result<Submenu> {
        let submenu = Submenu::new(&node.label, true);
        for child in &node.children {
            if child.children.is_empty() {
                self.add_item(app, &submenu, &child.label, &child.path, menus::command_for_path(&child.path, aliases))?;
            } else {
                submenu.append(&self.add_branch(app, child, aliases)?)?;
            }
        }
        Ok(submenu)
    }

    fn add_item(&mut self, app: &SoundApp, parent: &Submenu, label: &str, path: &str, command: Option<String>) -> muda::Result<()> {
        let (enabled, checked) = menus::item_state(app, path, command.as_deref());
        let shortcut = command.as_deref().and_then(menus::shortcut_for);
        let item = CheckMenuItem::new(label, enabled, checked, shortcut.and_then(accelerator));
        parent.append(&item)?;
        self.entries.push(Entry { item, command, shortcut, path: path.into(), enabled, checked });
        Ok(())
    }

    pub fn process(&mut self, app: &mut SoundApp, ctx: &egui::Context) {
        let held = ctx.input(|i| i.modifiers);
        while let Ok(event) = self.events.try_recv() {
            // A click changes state (and Cocoa flips the item's check mark): sync on the next pass.
            self.last_sync = None;
            if (event.id == "hide" || event.id == "hide_others")
                && let Some(mtm) = MainThreadMarker::new()
            {
                let ns = NSApplication::sharedApplication(mtm);
                if event.id == "hide" { ns.hide(None) } else { ns.hideOtherApplications(None) }
            } else if let Some(entry) = self.entries.iter().find(|e| e.item.id() == &event.id)
                && let Some(command) = &entry.command
                && command != "app.quit"
                && let Some((key, modifiers)) = entry.shortcut.and_then(|s| pressed(s, held))
            {
                // Chosen from the keyboard: AppKit took the key for the menu, so it goes on to the window as the key
                // it was, and the app's own key rules decide (a text field, a dialog, the session view). Quit is run,
                // not pressed: a dialog holding the keys would swallow ⌘Q.
                match command.as_str() {
                    // The system clipboard events, as egui-winit makes them from these keys.
                    "edit.copy" => ctx.send_viewport_cmd(egui::ViewportCommand::RequestCopy),
                    "edit.cut" => ctx.send_viewport_cmd(egui::ViewportCommand::RequestCut),
                    "edit.paste" => ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste),
                    _ => ctx.input_mut(|i| i.events.push(egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers })),
                }
                ctx.request_repaint();
            } else if let Some(entry) = self.entries.iter().find(|e| e.item.id() == &event.id)
                && let Some(command) = &entry.command
                && menus::item_state(app, &entry.path, Some(command)).0
            {
                if entry.path.is_empty() && (command.starts_with("window.") || command == "setup.preferences") {
                    // Application-menu window entries open their window rather than toggling it.
                    let _ = app.run(command, serde_json::json!({"value": true}));
                } else {
                    menus::invoke_menu(app, command, &entry.path);
                }
            }
        }
    }

    /// Refresh after engine/control changes; avoid touching Cocoa items with unchanged state.
    pub fn sync(&mut self, app: &SoundApp) {
        let now = std::time::Instant::now();
        if self.last_sync.is_some_and(|t| now.duration_since(t) < SYNC_EVERY) {
            return;
        }
        self.last_sync = Some(now);
        for entry in &mut self.entries {
            let (enabled, checked) = menus::item_state(app, &entry.path, entry.command.as_deref());
            if let Some(label) = menus::live_label(app, entry.command.as_deref())
                && entry.item.text() != label
            {
                entry.item.set_text(label);
            }
            if enabled != entry.enabled {
                entry.item.set_enabled(enabled);
                entry.enabled = enabled;
            }
            // Cocoa toggles check items on click, including ordinary command items.
            if checked != entry.checked || entry.item.is_checked() != checked {
                entry.item.set_checked(checked);
                entry.checked = checked;
            }
        }
    }
}

/// The key equivalent the menu shows for a shortcut: ⌘ chords only, so AppKit never takes a plain key, an F-key or a
/// Control chord from a text field. Descriptive shortcuts ("Cmd+Alt+0-5") have none.
fn accelerator(shortcut: &str) -> Option<Accelerator> {
    let (mods, _) = shortcuts::parse(shortcut)?;
    if mods.command { shortcut.parse().ok() } else { None }
}

/// The key press an item's shortcut stands for when the modifiers held now are the shortcut's: the item was chosen
/// from the keyboard. `None` for a click.
fn pressed(shortcut: &str, held: egui::Modifiers) -> Option<(egui::Key, egui::Modifiers)> {
    accelerator(shortcut)?;
    let (want, key) = shortcuts::parse(shortcut)?;
    (held.command && held.shift == want.shift && held.alt == want.alt && held.ctrl == want.ctrl).then_some((key, held))
}

impl Drop for NativeMenu {
    fn drop(&mut self) {
        self.menu.remove_for_nsapp();
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    }
}

#[cfg(test)]
mod tests {
    use super::{accelerator, pressed};
    use egui::{Key, Modifiers};

    /// Every ⌘ shortcut a menu item names shows as its key equivalent, so a new key name muda does not read is caught.
    #[test]
    fn every_command_chord_is_a_key_equivalent() {
        let ids = soundcraft_engine::command_specs().iter().map(|c| c.id).chain(soundcraft_ui_egui::menus::UI_COMMANDS.iter().map(|c| c.0));
        for id in ids {
            if let Some(s) = soundcraft_ui_egui::menus::shortcut_for(id)
                && soundcraft_ui_egui::shortcuts::parse(s).is_some_and(|(m, _)| m.command)
            {
                assert!(accelerator(s).is_some(), "{id}: {s}");
            }
        }
        assert!(accelerator("Shift+R").is_none() && accelerator("Ctrl+Up").is_none(), "no ⌘, no key equivalent");
    }

    #[test]
    fn only_the_shortcuts_own_modifiers_read_as_its_key() {
        let cmd = Modifiers { command: true, mac_cmd: true, ..Modifiers::NONE };
        assert_eq!(pressed("Cmd+Shift+S", Modifiers { shift: true, ..cmd }).map(|(k, _)| k), Some(Key::S));
        assert!(pressed("Cmd+Shift+S", cmd).is_none(), "Shift not held");
        assert!(pressed("Cmd+S", Modifiers::NONE).is_none(), "a click");
    }
}
