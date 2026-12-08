//! Small UI helpers.

use adw::prelude::*;
use gtk::{gdk, gio};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// Directory with our icons when running from a source checkout.
pub fn dev_icon_dir() -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/icons");
    p.canonicalize().ok().filter(|p| p.is_dir())
}

/// Whether our icons are installed system-wide.
pub fn icons_installed() -> bool {
    ["/usr/share/icons/hicolor", "/usr/local/share/icons/hicolor"]
        .iter()
        .any(|d| Path::new(d).join("symbolic/apps/linux-onedrive-synced-symbolic.svg").exists())
}

pub fn install_icon_search_path() {
    if !icons_installed()
        && let (Some(dir), Some(display)) = (dev_icon_dir(), gdk::Display::default())
    {
        gtk::IconTheme::for_display(&display).add_search_path(dir);
    }
}

/// Whether the embedded web view (Microsoft's sign-in page) can start.
///
/// WebKitGTK runs its helper processes in a sandbox made by `bwrap`, and
/// stops the whole app when that sandbox cannot be created. That happens
/// where unprivileged user namespaces are restricted: on Ubuntu 24.04 and
/// newer only programs with an AppArmor profile that allows them get one
/// (the package installs such a profile for `/usr/bin/linux-onedrive`; a copy
/// of the app run from elsewhere has none). Asked once, with the same tool.
pub fn web_view_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let probe = Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match probe {
            Ok(status) if !status.success() => {
                tracing::warn!(
                    "the sandbox for the built-in sign-in page can't be created here; using the web browser"
                );
                false
            }
            // It works, or there is no bwrap to ask (then WebKitGTK does not use it either).
            _ => true,
        }
    })
}

/// A row that acts as a button (libadwaita 1.6 has `ButtonRow`; this also
/// works with 1.5, which Ubuntu 24.04 ships).
pub fn button_row(title: &str, start_icon: Option<&str>, end_icon: Option<&str>) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).activatable(true).build();
    if let Some(icon) = start_icon {
        row.add_prefix(&gtk::Image::from_icon_name(icon));
    }
    if let Some(icon) = end_icon {
        row.add_suffix(&gtk::Image::from_icon_name(icon));
    }
    row
}

/// Open a folder, file or web address with the default application.
pub fn open_uri(parent: Option<&gtk::Window>, uri: &str) {
    // Local files and folders go through the file launcher: the desktop
    // portal's link handler, which the URI launcher uses, refuses file://
    // addresses ("The application launch failed").
    let file = if uri.starts_with('/') {
        Some(gio::File::for_path(uri))
    } else if uri.starts_with("file://") {
        Some(gio::File::for_uri(uri))
    } else {
        None
    };
    match file {
        Some(f) => gtk::FileLauncher::new(Some(&f)).launch(parent, gio::Cancellable::NONE, |r| {
            if let Err(e) = r {
                tracing::warn!("could not open: {e}");
            }
        }),
        None => gtk::UriLauncher::new(uri).launch(parent, gio::Cancellable::NONE, |r| {
            if let Err(e) = r {
                tracing::warn!("could not open: {e}");
            }
        }),
    }
}

/// Show a file in its folder (select it in the file manager).
pub fn show_in_folder(parent: Option<&gtk::Window>, path: &str) {
    let file = gio::File::for_path(path);
    gtk::FileLauncher::new(Some(&file)).open_containing_folder(parent, gio::Cancellable::NONE, |r| {
        if let Err(e) = r {
            tracing::warn!("could not show in folder: {e}");
        }
    });
}

/// Themed icon for a file name, like the file manager would use.
pub fn file_icon(name: &str, is_dir: bool) -> gio::Icon {
    if is_dir {
        return gio::ThemedIcon::new("folder").upcast();
    }
    let (ctype, _) = gio::content_type_guess(Some(name), None::<&[u8]>);
    gio::content_type_get_icon(&ctype)
}

pub fn copy_to_clipboard(widget: &impl IsA<gtk::Widget>, text: &str) {
    widget.as_ref().clipboard().set_text(text);
}

pub fn relative_time(unix: i64) -> String {
    let t = chrono::DateTime::from_timestamp(unix, 0).unwrap_or_default();
    od_core::fmt::relative_time(t, chrono::Utc::now())
}

/// Show a toast if the widget lives inside an AdwToastOverlay.
pub fn toast(overlay: &adw::ToastOverlay, text: &str) {
    overlay.add_toast(adw::Toast::new(text));
}

pub fn error_dialog(parent: &impl IsA<gtk::Widget>, heading: &str, body: &str) {
    let d = adw::AlertDialog::new(Some(heading), Some(body));
    d.add_response("ok", "OK");
    d.present(Some(parent));
}

/// The OneDrive folder for a folder picked in a dialog: an empty folder, or
/// one used for OneDrive before, is used as it is; in any other folder a
/// folder named like `current` is made inside it.
pub fn pick_folder(picked: &Path, current: &str) -> PathBuf {
    let empty = std::fs::read_dir(picked).is_ok_and(|mut d| d.next().is_none());
    let earlier = picked.file_name().is_some_and(|n| n.to_string_lossy().starts_with("OneDrive"));
    if empty || earlier {
        return picked.to_path_buf();
    }
    let name = Path::new(current).file_name().map(|n| n.to_owned()).unwrap_or_else(|| "OneDrive".into());
    picked.join(name)
}

/// Check `folder` with the service for account `account`, ask before using
/// it if it already holds files (they are added to OneDrive), then `apply`.
pub fn check_folder(parent: &impl IsA<gtk::Widget>, account: &str, folder: &str, apply: impl Fn() + 'static) {
    let (account, folder) = (account.to_string(), folder.to_string());
    let path = folder.clone();
    let parent = parent.clone().upcast::<gtk::Widget>();
    crate::client::call(
        async move { crate::client::account(&account).await?.check_folder(&path).await },
        move |r: zbus::Result<String>| {
            let problem = match r {
                Ok(p) => p,
                Err(e) => friendly(&e),
            };
            if !problem.is_empty() {
                error_dialog(&parent, "Can\u{2019}t use this folder", &problem);
                return;
            }
            let n = std::fs::read_dir(&folder).map(|d| d.count()).unwrap_or(0);
            if n == 0 {
                apply();
                return;
            }
            let d = adw::AlertDialog::new(
                Some("Use a folder that isn\u{2019}t empty?"),
                Some(&format!(
                    "{folder} has {n} item{} in it. {} uploaded to your OneDrive, and any with the same name as a file already online are kept as separate copies.",
                    if n == 1 { "" } else { "s" },
                    if n == 1 { "It will be" } else { "They will be" },
                )),
            );
            d.add_responses(&[("cancel", "Cancel"), ("use", "Use Folder")]);
            d.set_default_response(Some("cancel"));
            d.connect_response(None, move |_, r| {
                if r == "use" {
                    apply();
                }
            });
            d.present(Some(&parent));
        },
    );
}

/// Strip zbus's "org.freedesktop.DBus.Error.Failed: " prefix for display.
pub fn friendly(e: &zbus::Error) -> String {
    match e {
        zbus::Error::MethodError(_, Some(msg), _) => msg.clone(),
        other => other.to_string(),
    }
}

pub fn status_title(state: &str) -> &'static str {
    match state {
        "idle" => "Your files are synced",
        "syncing" | "starting" => "Syncing your files",
        "paused" => "Syncing is paused",
        "offline" => "You're offline",
        "error" => "Something went wrong",
        "signin-required" => "Sign in to keep syncing",
        "locked" => "Your keyring is locked",
        _ => "Set up Linux OneDrive",
    }
}

pub fn state_icon(state: &str) -> &'static str {
    match state {
        "idle" => "linux-onedrive-synced-symbolic",
        "syncing" | "starting" => "linux-onedrive-syncing-symbolic",
        "paused" | "locked" => "linux-onedrive-paused-symbolic",
        "offline" => "linux-onedrive-offline-symbolic",
        "error" => "linux-onedrive-error-symbolic",
        _ => "linux-onedrive-signedout-symbolic",
    }
}
