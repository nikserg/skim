pub mod ai;
pub mod badge;
pub mod commands;
pub mod db;
pub mod error;
pub mod mail;
pub mod net;
pub mod notify;
pub mod secrets;
pub mod state;

use serde_json::json;
use state::AppState;
use std::path::PathBuf;
use tauri::{Emitter, Manager};

/// Roaming app-data dir (`%APPDATA%\com.skim.app`) — the same place Tauri's
/// `app_data_dir()` resolves to on Windows, computed without an `AppHandle` so
/// the panic hook can reach it before setup runs.
fn app_data_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("com.skim.app"))
}

/// Past this a diagnostic log is old news; the file is started over rather than
/// grown forever. Small enough that it can never be a disk-space question.
const LOG_MAX_BYTES: u64 = 256 * 1024;

/// Append one timestamped line to a log file next to the database. A windowed
/// release build has no stderr, so `tracing` output is invisible where it
/// matters most — the user's own machine. Only rare, diagnosable events go
/// through here (panics, pathologically slow fetches), never message content.
pub(crate) fn append_log(file: &str, line: &str) {
    let Some(dir) = app_data_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(file);
    let oversized = std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX_BYTES);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(!oversized)
        .write(oversized)
        .truncate(oversized)
        .open(&path)
    {
        use std::io::Write;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ts}] {line}");
    }
}

/// A panic in a windowed release build has nowhere to print — stderr is not
/// attached — so a crash inside a DB closure or the sync worker would just look
/// like a freeze. Record every panic (payload + location) to `skim-panic.log`
/// and to the tracing log, then chain the default hook.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(target: "skim_lib", "panic: {info}");
        append_log("skim-panic.log", &info.to_string());
        default(info);
    }));
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = std::env::var("RUST_LOG")
            .ok()
            .and_then(|v| v.parse::<tracing_subscriber::filter::Targets>().ok())
            .unwrap_or_else(|| "skim_lib=info".parse().unwrap());
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer())
            .with(filter)
            .init();
    }

    install_panic_hook();

    // ring is the only rustls crypto backend we compile (Cargo.toml disables the
    // default aws-lc one), but keep the explicit install: if a dependency ever
    // re-enables a second backend, rustls would panic on every TLS handshake.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // A protocol-activated toast click relaunches Skim with a
            // `skim://…` argument, forwarded here to the running instance.
            if let Some(uri) = args.iter().find(|a| a.starts_with("skim://")) {
                notify::handle_skim_uri(app, uri, true);
            } else {
                // A plain second launch surfaces the running instance (it may
                // be hidden in the tray).
                show_main_window(app);
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // Visibility is controlled by us (tray / --minimized), not
                // by the previous session.
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        & !tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .register_asynchronous_uri_scheme_protocol("skim-cid", |ctx, request, responder| {
            // Serves cached inline (cid:) images to the message iframe:
            // http://skim-cid.localhost/<message_pk>/<url-encoded content id>
            // Answered off the UI thread and from the reader connection: a
            // synchronous lookup here would freeze the window for as long as
            // a sync pass held the writer.
            let not_found = || {
                tauri::http::Response::builder()
                    .status(404)
                    .body(Vec::new())
                    .expect("static response")
            };
            let path = request.uri().path().trim_start_matches('/').to_string();
            let Some((pk_str, cid_enc)) = path.split_once('/') else {
                return responder.respond(not_found());
            };
            let Ok(message_pk) = pk_str.parse::<i64>() else {
                return responder.respond(not_found());
            };
            let content_id = urlencoding_decode(cid_enc);
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn(async move {
                let file = app
                    .state::<AppState>()
                    .db
                    .read("cid_image", move |conn| {
                        db::bodies::get_attachment_by_cid(conn, message_pk, &content_id)
                    })
                    .await
                    .ok()
                    .flatten();
                let Some((path, mime)) = file.and_then(|f| Some((f.cache_path?, f.mime_type)))
                else {
                    return responder.respond(not_found());
                };
                responder.respond(match tokio::fs::read(&path).await {
                    Ok(bytes) => tauri::http::Response::builder()
                        .status(200)
                        .header("content-type", inline_image_type(mime.as_deref(), &bytes))
                        .body(bytes)
                        .unwrap_or_else(|_| not_found()),
                    Err(_) => not_found(),
                });
            });
        })
        .on_window_event(|window, event| {
            match event {
                // Closing the main window hides it to the tray; quitting is a
                // tray-menu action. Compose windows close normally.
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if window.label() == "main" {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
                // A chat window is only a view onto a chat the main window owns.
                // However it was closed — the ✕, Esc, Alt+F4 — that chat goes
                // back to being shown inline, so say so.
                tauri::WindowEvent::Destroyed => {
                    if let Some(id) = window
                        .label()
                        .strip_prefix("ai-chat-")
                        .and_then(|rest| rest.parse::<u64>().ok())
                    {
                        let app = window.app_handle();
                        let _ = app.emit("ai-chat:closed", json!({ "id": id }));
                        // The chat is going back into the app, so put the app
                        // where the user can see it — it may be in the tray.
                        show_main_window(app);
                    }
                }
                // Coming back to the app is the best warning we get that a
                // message is about to be opened — and after a wake from sleep
                // it arrives while the user is still finding their place in the
                // list. Reconnecting the body-fetch socket here means the click
                // costs a FETCH instead of a login. Free when already warm.
                tauri::WindowEvent::Focused(true) if window.label() == "main" => {
                    let app = window.app_handle().clone();
                    tauri::async_runtime::spawn(async move {
                        for handle in app.state::<AppState>().engines.lock().await.values() {
                            handle.warm_fetch();
                        }
                    });
                }
                _ => {}
            }
        })
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir).ok();
            notify::register_aumid();
            notify::register_url_scheme();
            let db = db::Db::open(&data_dir.join("skim.db"))?;
            app.manage(AppState::new(db.clone(), data_dir.clone()));

            let locale = db
                .with(|conn| db::queries::get_setting(conn, "locale"))
                .ok()
                .flatten()
                .unwrap_or_else(|| "en".into());
            setup_tray(app.handle(), &locale)?;

            // Autostart is on by default. The registry entry is reconciled
            // with the stored preference on every launch — the uninstaller
            // removes the Run key, so a reinstall must recreate it.
            {
                use tauri_plugin_autostart::ManagerExt;
                let wanted = db
                    .with(|conn| db::queries::get_setting(conn, "autostart"))
                    .ok()
                    .flatten()
                    .is_none_or(|v| v == "1");
                let autolaunch = app.autolaunch();
                match (wanted, autolaunch.is_enabled().unwrap_or(false)) {
                    (true, false) => {
                        let _ = autolaunch.enable();
                    }
                    (false, true) => {
                        let _ = autolaunch.disable();
                    }
                    _ => {}
                }
            }

            // `--minimized` (autostart) keeps the window hidden in the tray —
            // except right after a self-update: the installer relaunches Skim
            // with the old process args, but the user explicitly clicked
            // "Restart" and expects the window back. `prepare_update` sets this
            // one-shot flag just before handing over to the installer.
            let update_relaunch = db
                .with(|conn| db::queries::get_setting(conn, "update_relaunch"))
                .ok()
                .flatten()
                .is_some_and(|v| v == "1");
            if update_relaunch {
                let _ = db.with(|conn| db::queries::set_setting(conn, "update_relaunch", "0"));
                // Closes the pair `prepare_update` opened: one file says what
                // the old build did on the way out and which build came back.
                append_log(
                    "skim-update.log",
                    &format!("relaunched into v{}", env!("CARGO_PKG_VERSION")),
                );
            }
            let minimized = std::env::args().any(|a| a == "--minimized");
            if !minimized || update_relaunch {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            // Cold start from a toast click: stash the target so the frontend
            // opens it once its listeners attach (via take_pending_open). The
            // running-app case goes through the single-instance handler above.
            if let Some(uri) = std::env::args().find(|a| a.starts_with("skim://")) {
                notify::handle_skim_uri(app.handle(), &uri, false);
            }

            // Resume syncing for known accounts.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<AppState>();
                let accounts = match state.db.call(|conn| db::accounts::list(conn)).await {
                    Ok(a) => a,
                    Err(e) => {
                        tracing::error!(error = %e, "cannot list accounts on startup");
                        return;
                    }
                };
                let mut engines = state.engines.lock().await;
                for account in accounts {
                    let sync_handle = mail::sync::spawn(
                        handle.clone(),
                        state.db.clone(),
                        account.clone(),
                        state.data_dir.clone(),
                    );
                    engines.insert(account.id, sync_handle);
                }
            });

            // The unread badge is deliberately *not* painted from cached
            // counts here: after a day away they describe yesterday, and mail
            // read elsewhere since would flash a stale count. Each engine
            // paints it after its first inbox sync attempt (cached counts are
            // the fallback when that attempt fails), see `Engine::sync_inbox`.

            // A successful self-update leaves the installer behind in
            // `%TEMP%\Skim-{version}-updater-{rand}\` — the updater plugin
            // keeps that dir alive across its own process::exit and never
            // gets a chance to delete it. Sweep leftovers from past updates.
            tauri::async_runtime::spawn(async {
                let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
                    return;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    if name.starts_with("skim-") && name.contains("-updater-") {
                        let _ = std::fs::remove_dir_all(entry.path());
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::accounts::autoconfig_lookup,
            commands::accounts::google_oauth_available,
            commands::accounts::microsoft_oauth_available,
            commands::accounts::list_accounts,
            commands::accounts::add_account,
            commands::accounts::start_google_oauth,
            commands::accounts::start_microsoft_oauth,
            commands::accounts::update_account_identity,
            commands::accounts::remove_account,
            commands::accounts::inbox_unread_counts,
            commands::mail::list_folders,
            commands::mail::folder_account_id,
            commands::mail::list_threads,
            commands::mail::list_messages,
            commands::mail::list_unified_folders,
            commands::mail::list_unified_threads,
            commands::mail::list_unified_messages,
            commands::mail::folder_ref,
            commands::mail::get_thread,
            commands::mail::get_message_body,
            commands::ai::ai_translate,
            commands::mail::allow_remote_images,
            commands::mail::mark_read,
            commands::mail::set_starred,
            commands::mail::archive_messages,
            commands::mail::delete_messages,
            commands::mail::report_spam,
            commands::mail::move_targets,
            commands::mail::move_messages,
            commands::mail::folder_message_count,
            commands::mail::rename_folder,
            commands::mail::delete_folder,
            commands::mail::unsubscribe,
            commands::mail::save_attachment,
            commands::mail::open_attachment,
            commands::mail::sync_now,
            commands::mail::take_pending_open,
            commands::mail::open_thread_in_main,
            commands::compose::create_draft,
            commands::compose::get_draft,
            commands::compose::update_draft,
            commands::compose::set_draft_account,
            commands::compose::save_server_draft,
            commands::compose::edit_draft,
            commands::compose::delete_draft,
            commands::compose::get_reply_template,
            commands::compose::send_draft,
            commands::compose::open_compose_window,
            commands::compose::suggest_addresses,
            commands::compose::add_draft_attachment,
            commands::compose::list_draft_attachments,
            commands::compose::remove_draft_attachment,
            commands::invites::rsvp_invite,
            commands::invites::open_invite_ics,
            commands::ai::ai_set_key,
            commands::ai::ai_set_custom,
            commands::ai::ai_key_status,
            commands::ai::ai_clear_key,
            commands::ai::openrouter_models,
            commands::ai::ollama_models,
            commands::ai::ai_cancel,
            commands::ai::ai_compose,
            commands::ai::ai_ask,
            commands::ai::ai_chat,
            commands::ai::ai_analyze_style,
            commands::ai::ai_recap,
            commands::ai::open_ai_window,
            commands::search::search_messages,
            commands::search::prefetch_search_bodies,
            commands::search::thread_message_ids,
            commands::search::thread_message_ids_bulk,
            commands::settings::get_settings,
            commands::settings::set_setting,
            commands::settings::log_frontend_error,
            commands::settings::open_credential_manager,
            commands::settings::prepare_update,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        // Hiding to the tray only hides the webview — no frontend code runs
        // again on the way back. Say so, so a view left stale or empty by a
        // failed load can put itself right instead of waiting for the next
        // sync pass.
        let _ = window.emit("window:shown", ());
    }
    // Hiding the window to the tray destroys its taskbar button, and Windows
    // does not restore the overlay icon when the button is recreated on show —
    // so re-apply the unread badge. A short delay lets the shell register the
    // new taskbar button before we set the overlay on it.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        badge::refresh(&app).await;
    });
}

fn tray_labels(locale: &str) -> (&'static str, &'static str) {
    match locale {
        "ru" => ("Открыть Skim", "Выход"),
        "de" => ("Skim öffnen", "Beenden"),
        "fr" => ("Ouvrir Skim", "Quitter"),
        "es" => ("Abrir Skim", "Salir"),
        "it" => ("Apri Skim", "Esci"),
        "pl" => ("Otwórz Skim", "Zakończ"),
        "sr" => ("Otvori Skim", "Izlaz"),
        "zh" => ("打开 Skim", "退出"),
        "ja" => ("Skim を開く", "終了"),
        "ko" => ("Skim 열기", "종료"),
        _ => ("Open Skim", "Quit"),
    }
}

fn setup_tray(app: &tauri::AppHandle, locale: &str) -> tauri::Result<()> {
    use tauri::menu::{Menu, MenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let (open_label, quit_label) = tray_labels(locale);
    let open = MenuItem::with_id(app, "open", open_label, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;

    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().expect("bundled icon").clone())
        .tooltip("Skim")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// Content type for a cached inline part. Many senders file embedded images
/// as `application/octet-stream`, which the iframe will not paint, so when the
/// stored type is not an image the common formats are recognized by their
/// magic bytes.
fn inline_image_type<'a>(stored: Option<&'a str>, bytes: &[u8]) -> &'a str {
    if let Some(mime) = stored.filter(|m| m.to_ascii_lowercase().starts_with("image/")) {
        return mime;
    }
    if bytes.starts_with(b"\x89PNG") {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        stored.unwrap_or("application/octet-stream")
    }
}

fn urlencoding_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::inline_image_type;

    #[test]
    fn inline_image_type_trusts_a_stored_image_type() {
        assert_eq!(
            inline_image_type(Some("image/png"), b"whatever"),
            "image/png"
        );
    }

    #[test]
    fn inline_image_type_sniffs_mislabelled_images() {
        let octet = Some("application/octet-stream");
        assert_eq!(inline_image_type(octet, b"\x89PNG\r\n\x1a\n"), "image/png");
        assert_eq!(
            inline_image_type(octet, &[0xFF, 0xD8, 0xFF, 0xE0]),
            "image/jpeg"
        );
        assert_eq!(inline_image_type(None, b"GIF89a"), "image/gif");
        assert_eq!(
            inline_image_type(octet, b"RIFF\0\0\0\0WEBPVP8 "),
            "image/webp"
        );
        assert_eq!(
            inline_image_type(octet, b"%PDF-1.7"),
            "application/octet-stream"
        );
        assert_eq!(inline_image_type(None, b""), "application/octet-stream");
    }
}
