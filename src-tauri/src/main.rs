#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard_share;

use serde::Deserialize;

fn default_offset_x() -> i32 {
    0
}
fn default_offset_y() -> i32 {
    0
}

fn default_clipboard_retention_days() -> u64 {
    7
}
fn default_clipboard_max_entries() -> usize {
    50
}

#[derive(Debug, Deserialize)]
struct AppConfig {
    shortcut: String,

    #[serde(default = "default_offset_x")]
    offset_x: i32,

    #[serde(default = "default_offset_y")]
    offset_y: i32,

    // --- Presse-papier partagé (voir clipboard_share.rs) ---
    #[serde(default)]
    clipboard_enabled: bool,
    /// Dossier commun (point de montage SMB sous Linux, chemin UNC sous Windows).
    #[serde(default)]
    clipboard_share_path: Option<String>,
    /// Passphrase commune à tous les postes (clé de chiffrement des entrées).
    #[serde(default)]
    clipboard_passphrase: Option<String>,
    /// 0 = pas de limite d'âge.
    #[serde(default = "default_clipboard_retention_days")]
    clipboard_retention_days: u64,
    /// 0 = pas de limite de nombre.
    #[serde(default = "default_clipboard_max_entries")]
    clipboard_max_entries: usize,
    /// Raccourcis globaux (Windows/macOS/X11 ; sous Wayland, utiliser
    /// `command-memo --clip-push` / `--clip-pick` dans un raccourci du bureau).
    #[serde(default)]
    clipboard_push_shortcut: Option<String>,
    #[serde(default)]
    clipboard_pick_shortcut: Option<String>,
}

use once_cell::sync::Lazy;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::path::BaseDirectory;
use tauri::PhysicalPosition;
use tauri::{
    menu::{MenuBuilder, MenuItemBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, WindowEvent, Wry,
};
use clipboard_share::{ClipState, Retention, ShareStore};
use tauri_plugin_dialog;
use tauri_plugin_fs;
use tauri_plugin_autostart;
use tauri_plugin_clipboard_manager;
use tauri_plugin_global_shortcut::{GlobalShortcut, Shortcut, ShortcutState};
use tauri_plugin_sql::{Builder, Migration, MigrationKind};

fn ensure_icon_dir(app: &tauri::AppHandle) -> std::path::PathBuf {
    let dir = app.path().resolve("icons", BaseDirectory::AppData).unwrap();

    std::fs::create_dir_all(&dir).ok();
    dir
}

// Sous Wayland, le curseur global n'est pas accessible (tao renvoie (0,0)) et
// XGrabKey (global-hotkey) n'est pas relayé par le compositeur pour les apps
// tierces : on bascule sur le moniteur primaire et on laisse le raccourci
// clavier être déclenché depuis l'extérieur (voir tauri_plugin_single_instance).
fn is_wayland() -> bool {
    std::env::var("WAYLAND_DISPLAY").is_ok()
}

// Sous Wayland, on ne connaît l'écran réel qu'une fois la fenêtre mappée par
// le compositeur (il ignore nos set_position/appelle sa propre heuristique de
// placement). Ce flag signale au handler `Focused(true)` qu'un resize post-show
// est attendu, pour corriger la taille une fois `current_monitor()` fiable.
static PENDING_WAYLAND_RESIZE: AtomicBool = AtomicBool::new(false);

fn toggle_main_window(app: &tauri::AppHandle) {
    let window = app.get_webview_window("main").unwrap();
    let visible = window.is_visible().unwrap_or(false);
    if visible {
        let _ = window.hide();
    } else {
        if is_wayland() {
            PENDING_WAYLAND_RESIZE.store(true, Ordering::SeqCst);
        }
        let _ = show_on_active_monitor(app, &window);
    }
}

// Sous Wayland, `set_position` n'a jamais d'effet (le compositeur ignore le
// placement absolu demandé par le client). Le premier `show()` a donc centré
// la fenêtre sur l'écran actif en se basant sur la mauvaise taille (celle du
// premier moniteur listé, prise avant qu'on sache où elle allait apparaître) :
// le coin haut-gauche reste figé sur ce mauvais centrage, même après
// `set_size`. La seule façon de faire recentrer par le compositeur est de
// cacher puis réafficher la fenêtre une fois qu'elle a la bonne taille — un
// nouvel affichage à la taille exacte de l'écran se recentre pile sur (0,0).
fn resize_to_current_monitor(window: &tauri::Window<Wry>) {
    let Ok(Some(monitor)) = window.current_monitor() else {
        return;
    };
    let size = *monitor.size();

    if window.outer_size().map(|s| s == size).unwrap_or(false) {
        return;
    }

    let _ = window.hide();
    let _ = window.set_size(size);
    let _ = window.show();
    let _ = window.set_focus();
}

/// Doit rester égal à `identifier` dans tauri.conf.json (vérifié par un test).
/// Dupliqué ici car la config est lue avant que Tauri soit initialisé.
const APP_IDENTIFIER: &str = "com.jychaillou.command-memo";
const CONFIG_FILE: &str = "config.json";

/// Emplacements candidats pour `config.json`, par ordre de priorité :
/// 1. dossier de config de l'app, à côté de `commands.db` (même calcul que
///    `app.path().app_config_dir()` de Tauri) — ex. `~/.config/<id>/`,
///    `%APPDATA%\<id>\` ;
/// 2. à côté de l'exécutable (emplacement historique sous Windows) ;
/// 3. répertoire courant (historique, dépend de comment l'app est lancée).
fn config_candidates() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(dir) = dirs::config_dir() {
        v.push(dir.join(APP_IDENTIFIER).join(CONFIG_FILE));
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)) {
        v.push(dir.join(CONFIG_FILE));
    }
    v.push(PathBuf::from(CONFIG_FILE));
    v
}

fn load_config() -> AppConfig {
    let candidates = config_candidates();
    let found = candidates
        .iter()
        .find_map(|p| fs::read_to_string(p).ok().map(|c| (p, c)));

    let content = match found {
        Some((path, content)) => {
            println!("⚙️ config : {}", path.display());
            content
        }
        None => {
            println!(
                "⚠️ config.json introuvable (cherché dans : {}), config par défaut",
                candidates
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            r#"{"shortcut":"CmdOrControl+Alt+Space","offset_x":-9,"offset_y":-1}"#.to_string()
        }
    };

    serde_json::from_str(&content).expect("❌ invalid config.json format")
}

static CONFIG: Lazy<AppConfig> = Lazy::new(|| load_config());

/// Construit le store du presse-papier partagé depuis la config, ou `None`
/// (avec un message) si la feature est désactivée ou incomplète.
fn build_clip_store() -> Option<Arc<ShareStore>> {
    if !CONFIG.clipboard_enabled {
        return None;
    }
    let path = CONFIG.clipboard_share_path.as_deref().filter(|p| !p.is_empty());
    let pass = CONFIG.clipboard_passphrase.as_deref().filter(|p| !p.is_empty());
    let (Some(path), Some(pass)) = (path, pass) else {
        eprintln!(
            "⚠️ clipboard_enabled mais clipboard_share_path / clipboard_passphrase manquant : feature désactivée"
        );
        return None;
    };
    let retention = Retention {
        max_age: (CONFIG.clipboard_retention_days > 0)
            .then(|| Duration::from_secs(CONFIG.clipboard_retention_days * 86_400)),
        max_entries: (CONFIG.clipboard_max_entries > 0).then_some(CONFIG.clipboard_max_entries),
    };
    println!("📋 Presse-papier partagé : {path}");
    Some(Arc::new(ShareStore::new(
        path,
        pass,
        clipboard_share::local_hostname(),
        retention,
    )))
}

/// Raccourcis globaux du presse-papier partagé, parsés une seule fois
/// (`None` si absent, invalide, ou feature désactivée).
fn parse_clip_shortcut(raw: &Option<String>, name: &str) -> Option<Shortcut> {
    if !CONFIG.clipboard_enabled {
        return None;
    }
    let raw = raw.as_deref().filter(|s| !s.is_empty())?;
    match Shortcut::from_str(raw) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("⚠️ {name} invalide ({raw}) : {e:?}");
            None
        }
    }
}
static CLIP_PUSH_SHORTCUT: Lazy<Option<Shortcut>> =
    Lazy::new(|| parse_clip_shortcut(&CONFIG.clipboard_push_shortcut, "clipboard_push_shortcut"));
static CLIP_PICK_SHORTCUT: Lazy<Option<Shortcut>> =
    Lazy::new(|| parse_clip_shortcut(&CONFIG.clipboard_pick_shortcut, "clipboard_pick_shortcut"));

const ARG_CLIP_PUSH: &str = "--clip-push";
const ARG_CLIP_PICK: &str = "--clip-pick";

/// Action demandée par les arguments de la ligne de commande (relance via
/// single-instance ou premier lancement).
enum CliAction {
    ClipPush,
    ClipPick,
    None,
}

fn cli_action(args: &[String]) -> CliAction {
    // args[0] = chemin du binaire.
    let flags = args.iter().skip(1);
    for a in flags {
        match a.as_str() {
            ARG_CLIP_PUSH => return CliAction::ClipPush,
            ARG_CLIP_PICK => return CliAction::ClipPick,
            _ => {}
        }
    }
    CliAction::None
}

/// Affiche la fenêtre principale et demande au frontend le mode "picker".
fn show_clip_picker(app: &tauri::AppHandle) {
    if app.state::<ClipState>().0.is_none() {
        eprintln!("⚠️ clip-pick ignoré : presse-papier partagé désactivé");
        return;
    }
    let window = app.get_webview_window("main").unwrap();
    if !window.is_visible().unwrap_or(false) {
        if is_wayland() {
            PENDING_WAYLAND_RESIZE.store(true, Ordering::SeqCst);
        }
        let _ = show_on_active_monitor(app, &window);
    } else {
        let _ = window.set_focus();
    }
    clipboard_share::PENDING_PICK.store(true, Ordering::SeqCst);
    let _ = app.emit(clipboard_share::EVENT_PICK, ());
}

/// Exécute l'action CLI. Renvoie `false` si aucun flag reconnu.
fn run_cli_action(app: &tauri::AppHandle, args: &[String]) -> bool {
    match cli_action(args) {
        CliAction::ClipPush => clipboard_share::push_local_clipboard(app),
        CliAction::ClipPick => show_clip_picker(app),
        CliAction::None => return false,
    }
    true
}

/// Raccourcis enregistrés auprès de global-shortcut (principal + clipboard).
fn all_shortcuts() -> Vec<Shortcut> {
    let mut v = vec![Shortcut::from_str(&CONFIG.shortcut).expect("Invalid shortcut in config")];
    v.extend(CLIP_PUSH_SHORTCUT.iter().copied());
    v.extend(CLIP_PICK_SHORTCUT.iter().copied());
    v
}

#[tauri::command]
fn list_user_icons(app: tauri::AppHandle) -> Vec<String> {
    let dir = ensure_icon_dir(&app);

    std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                .filter(|name| name.ends_with(".svg"))
                .collect()
        })
        .unwrap_or_default()
}

#[tauri::command]
fn get_user_icon_dir(app: tauri::AppHandle) -> String {
    let dir = app.path().app_data_dir().unwrap().join("icons");

    dir.to_string_lossy().to_string()
}

fn main() {
    tauri::Builder::default()
        // ✅ Single instance : doit être le premier plugin enregistré.
        // Relance sur un raccourci clavier système (ex: GNOME Custom Shortcut)
        // -> toggle la fenêtre déjà lancée au lieu d'ouvrir une 2e instance.
        // Arguments `--clip-push` / `--clip-pick` : actions du presse-papier
        // partagé (raccourcis bureau sous Wayland), sinon toggle classique.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !run_cli_action(app, &args) {
                toggle_main_window(app);
            }
        }))
        // ✅ Auto-update (msi Windows / AppImage Linux)
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::Builder::new().build())
        // ✅ Clipboard Manager
        .plugin(tauri_plugin_clipboard_manager::init())
        // ✅ Notifications (retour du push presse-papier partagé, fenêtre cachée)
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // ✅ Export file
         .plugin(tauri_plugin_dialog::init())
         .plugin(tauri_plugin_fs::init())
        // ✅ Global Shortcut
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, shortcut, event| {
                    // println!("{:?}", shortcut);
                    match event.state {
                        ShortcutState::Pressed => {
                            println!("🔵 Pressed: {:?}", shortcut);
                            if CLIP_PUSH_SHORTCUT.as_ref() == Some(shortcut) {
                                clipboard_share::push_local_clipboard(app);
                            } else if CLIP_PICK_SHORTCUT.as_ref() == Some(shortcut) {
                                show_clip_picker(app);
                            } else {
                                toggle_main_window(app);
                            }
                        }
                        ShortcutState::Released => {
                            println!("⚪ Released: {:?}", shortcut);
                        }
                    }
                })
                .build(),
        )
        .manage(ClipState(build_clip_store()))
        .invoke_handler(tauri::generate_handler![
            get_user_icon_dir,
            list_user_icons,
            clipboard_share::share_push,
            clipboard_share::share_list,
            clipboard_share::share_delete,
            clipboard_share::share_enabled,
            clipboard_share::share_take_pending_pick,
        ])
        // ✅ SQL plugin
        .plugin(
            Builder::default()
                .add_migrations(
                    "sqlite:commands.db",
                    vec![
                    Migration {
                        version: 1,
                        description: "create commands table",
                        sql: "
                                CREATE TABLE IF NOT EXISTS commands (
                                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                                    name TEXT NOT NULL,
                                    description TEXT,
                                    command TEXT NOT NULL,
                                    icon TEXT
                                );
                            ",
                        kind: MigrationKind::Up,
                    },
                    Migration {
                        version: 2,
                        description: "add workspaces and templates",
                        sql: "
                            -- workspaces
                            CREATE TABLE IF NOT EXISTS workspaces (
                                id INTEGER PRIMARY KEY AUTOINCREMENT,
                                name TEXT NOT NULL UNIQUE
                            );

                            -- add workspace_id to commands
                            ALTER TABLE commands
                            ADD COLUMN workspace_id INTEGER;

                            -- templates
                            CREATE TABLE IF NOT EXISTS templates (
                                id INTEGER PRIMARY KEY AUTOINCREMENT,
                                name TEXT NOT NULL,
                                description TEXT,
                                content TEXT NOT NULL,
                                icon TEXT,
                                workspace_id INTEGER,
                                FOREIGN KEY(workspace_id) REFERENCES workspaces(id)
                            );

                            -- template parameters
                            CREATE TABLE IF NOT EXISTS template_params (
                                id INTEGER PRIMARY KEY AUTOINCREMENT,
                                template_id INTEGER NOT NULL,
                                name TEXT NOT NULL,
                                type TEXT NOT NULL,
                                placeholder TEXT,
                                description TEXT,
                                FOREIGN KEY(template_id) REFERENCES templates(id)
                            );
                        ",
                        kind: MigrationKind::Up,
                    },
                    Migration {
                        version: 3,
                        description: "add workspace save",
                        sql: "
                            -- workspaces
                            ALTER TABLE workspaces ADD COLUMN last_used INTEGER DEFAULT 0;
                        ",
                        kind: MigrationKind::Up,
                    },
                    Migration {
                        version: 4,
                        description: "add language type for templates",
                        sql: "
                            -- workspaces
                            ALTER TABLE templates ADD COLUMN type TEXT DEFAULT '';
                        ",
                        kind: MigrationKind::Up,
                    },
                ],
                )
                .build(),
        )
        .setup(|app| {
            let window = app.get_webview_window("main").unwrap();

            /* shortcut part  */
            // ✅ CRUCIAL POUR WINDOWS
            window.set_decorations(false)?;

            let shortcuts = app.state::<GlobalShortcut<Wry>>();

            for custom_shortcut in all_shortcuts() {
                // Désenregistre la hotkey au cas où
                let _ = shortcuts.unregister(custom_shortcut);

                // Enregistrement safe
                match shortcuts.register(custom_shortcut) {
                    Ok(_) => println!("✅ Hotkey enregistrée : {}", custom_shortcut),
                    Err(e) => eprintln!("⚠️ Impossible d'enregistrer la hotkey : {:?}", e),
                }
            }

            /* !shortcut part  */

            /* tray part  */
            let show_app = MenuItemBuilder::with_id("show", "Show").build(app)?;
            let quit_app = MenuItemBuilder::with_id("quit", "Quit").build(app)?;
            let menu = MenuBuilder::new(app)
                .items(&[&show_app, &quit_app])
                .build()?;
            let _tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().unwrap().clone())
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "show" => {
                        println!("🟢 Show application");
                        let _ = show_on_active_monitor(app, &window);
                    }
                    "quit" => {
                        println!("❌ Quit application");
                        app.exit(0);
                    }
                    _ => (),
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(webview_window) = app.get_webview_window("main") {
                            let _ = show_on_active_monitor(app, &webview_window);
                        }
                    }
                })
                .build(app)?;

            /* !tray part  */

            // Premier lancement avec `--clip-push` / `--clip-pick` (l'app ne
            // tournait pas encore) : même traitement qu'une relance.
            let args: Vec<String> = std::env::args().collect();
            run_cli_action(app.handle(), &args);

            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { .. } => {
                // Désenregistre les hotkeys à la fermeture
                let shortcuts = window.state::<GlobalShortcut<Wry>>();
                for custom_shortcut in all_shortcuts() {
                    let _ = shortcuts.unregister(custom_shortcut);
                }
            }
            WindowEvent::Focused(true) => {
                // La fenêtre vient d'être mappée par le compositeur : sous
                // Wayland, c'est le premier moment où `current_monitor()` est
                // fiable pour corriger la taille (voir PENDING_WAYLAND_RESIZE).
                if PENDING_WAYLAND_RESIZE.swap(false, Ordering::SeqCst) {
                    resize_to_current_monitor(window);
                }
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri app");
}

fn first_available_monitor(app: &tauri::AppHandle) -> Option<tauri::Monitor> {
    app.available_monitors().ok()?.into_iter().next()
}

fn monitor_from_cursor(app: &tauri::AppHandle) -> Option<tauri::Monitor> {
    let cursor_pos = app.cursor_position().ok()?;

    let monitors = app.available_monitors().ok()?;

    monitors.into_iter().find(|m| {
        let pos = m.position();
        let size = m.size();

        cursor_pos.x >= pos.x as f64
            && cursor_pos.x <= (pos.x + size.width as i32) as f64
            && cursor_pos.y >= pos.y as f64
            && cursor_pos.y <= (pos.y + size.height as i32) as f64
    })
}
fn show_on_active_monitor(
    app: &tauri::AppHandle,
    window: &tauri::WebviewWindow,
) -> tauri::Result<()> {
    // Sous Wayland : la position du curseur n'est pas exposée globalement
    // (tao renvoie toujours (0,0)) et `primary_monitor()` retourne toujours
    // None côté GDK/Wayland (pas de notion de moniteur "primaire" dans le
    // protocole Wayland). On prend donc le premier moniteur listé par
    // `available_monitors()`, qui lui fonctionne indépendamment de la
    // visibilité de la fenêtre et du backend d'affichage.
    let monitor = if is_wayland() {
        first_available_monitor(app)
    } else {
        monitor_from_cursor(app).or_else(|| window.primary_monitor().ok().flatten())
    };

    if let Some(monitor) = monitor {
        let size = monitor.size();
        let position = monitor.position();

        window.set_position(PhysicalPosition::new(position.x, position.y))?;
        window.set_size(*size)?;
        window.set_position(PhysicalPosition::new(
            position.x + &CONFIG.offset_x,
            position.y + &CONFIG.offset_y,
        ))?;
    }

    window.show()?;
    window.set_focus()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(args: &[&str]) -> &'static str {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match cli_action(&args) {
            CliAction::ClipPush => "push",
            CliAction::ClipPick => "pick",
            CliAction::None => "none",
        }
    }

    #[test]
    fn app_identifier_matches_tauri_conf() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        assert_eq!(conf["identifier"], APP_IDENTIFIER);
    }

    #[test]
    fn config_candidates_order() {
        let c = config_candidates();
        assert!(c[0].ends_with(format!("{APP_IDENTIFIER}/{CONFIG_FILE}")));
        assert_eq!(c.last().unwrap(), &PathBuf::from(CONFIG_FILE));
    }

    #[test]
    fn cli_action_parsing() {
        assert_eq!(action(&["/usr/bin/command-memo"]), "none");
        assert_eq!(action(&["/usr/bin/command-memo", "--clip-push"]), "push");
        assert_eq!(action(&["/usr/bin/command-memo", "--clip-pick"]), "pick");
        assert_eq!(action(&["/usr/bin/command-memo", "--autostart", "--clip-pick"]), "pick");
        // Le chemin du binaire (args[0]) n'est jamais interprété comme flag.
        assert_eq!(action(&["--clip-push"]), "none");
        assert_eq!(action(&[]), "none");
    }
}
