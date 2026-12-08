//! Refresh-token storage: the Secret Service (GNOME Keyring / oo7) when
//! available, otherwise a 0600 file in the account's data directory.
//! Tokens are never logged.

use od_graph::TokenSet;
use std::path::PathBuf;

const ATTR_APP: &str = "application";
const ATTR_ACCOUNT: &str = "account";

fn file_path(account_id: &str) -> PathBuf {
    od_core::paths::account_dir(account_id).join("token.json")
}

fn attrs(account_id: &str) -> [(&'static str, String); 2] {
    [(ATTR_APP, od_core::APP_ID.to_string()), (ATTR_ACCOUNT, account_id.to_string())]
}

/// The keyring can't be read yet: it is locked, or not answering. It is
/// unlocked at login, sometimes a little after this service started (a new
/// session replacing an old one starts a fresh, locked keyring daemon).
#[derive(Debug)]
pub struct NotReady;

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the keyring is locked")
    }
}

impl std::error::Error for NotReady {}

pub fn not_ready(e: &anyhow::Error) -> bool {
    e.is::<NotReady>()
}

/// Set once the Secret Service turned out to be missing, so later token
/// saves don't wait for it again.
static KEYRING_UNAVAILABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

enum Ring {
    Ready(oo7::Keyring),
    /// No Secret Service on this system: tokens live in the file.
    Missing,
    /// It didn't answer in time; it may later.
    NoAnswer,
}

/// The keyring; `prompt` asks the desktop to show its unlock prompt if it
/// is locked.
async fn keyring(prompt: bool) -> Ring {
    use std::sync::atomic::Ordering;
    if KEYRING_UNAVAILABLE.load(Ordering::Relaxed) {
        return Ring::Missing;
    }
    match tokio::time::timeout(std::time::Duration::from_secs(5), oo7::Keyring::new()).await {
        Ok(Ok(k)) => {
            // Not waiting forever for an unanswered prompt; the keyring is
            // checked again later anyway.
            if prompt && let Ok(true) = k.is_locked().await {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(120), k.unlock()).await;
            }
            Ring::Ready(k)
        }
        Ok(Err(e)) => {
            tracing::warn!("secret service unavailable ({e}); using a private file for tokens");
            KEYRING_UNAVAILABLE.store(true, Ordering::Relaxed);
            Ring::Missing
        }
        Err(_) => {
            tracing::warn!("the secret service did not answer");
            Ring::NoAnswer
        }
    }
}

pub async fn save(account_id: &str, label_email: &str, tokens: &TokenSet) -> anyhow::Result<()> {
    let json = serde_json::to_string(tokens)?;
    if let Ring::Ready(k) = keyring(true).await {
        let label = format!("Linux OneDrive ({label_email})");
        match k.create_item(&label, &attrs(account_id), json.as_str(), true).await {
            Ok(()) => {
                let _ = std::fs::remove_file(file_path(account_id));
                return Ok(());
            }
            Err(e) => tracing::warn!("could not store the token in the keyring: {e}"),
        }
    }
    save_file(account_id, &json)
}

fn save_file(account_id: &str, json: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let p = file_path(account_id);
    if let Some(dir) = p.parent() {
        od_core::paths::ensure_private_dir(dir)?;
    }
    let tmp = p.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(json.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(tmp, p)?;
    Ok(())
}

/// The account's tokens, `None` if it has none. Fails with [`NotReady`]
/// while the keyring holding them is locked (see [`UnlockPrompt`]).
pub async fn load(account_id: &str) -> anyhow::Result<Option<TokenSet>> {
    // Saving to the keyring removes the file, so a file is the newest: a
    // refresh saved while the keyring was locked, or a system without one.
    match std::fs::read(file_path(account_id)) {
        Ok(b) => return Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let k = match keyring(false).await {
        Ring::Ready(k) => k,
        Ring::Missing => return Ok(None),
        Ring::NoAnswer => return Err(NotReady.into()),
    };
    let items = k.search_items(&attrs(account_id)).await?;
    let Some(item) = items.first() else { return Ok(None) };
    match item.secret().await {
        Ok(secret) => Ok(Some(serde_json::from_slice(secret.as_bytes())?)),
        Err(_) if item.is_locked().await.unwrap_or(true) => Err(NotReady.into()),
        Err(e) => Err(e.into()),
    }
}

/// Forget the account's tokens; `prompt` asks to unlock the keyring first.
pub async fn delete(account_id: &str, prompt: bool) {
    if let Ring::Ready(k) = keyring(prompt).await {
        let _ = k.delete(&attrs(account_id)).await;
    }
    let _ = std::fs::remove_file(file_path(account_id));
}

#[zbus::proxy(
    interface = "org.freedesktop.Secret.Service",
    default_service = "org.freedesktop.secrets",
    default_path = "/org/freedesktop/secrets"
)]
trait SecretService {
    fn read_alias(&self, name: &str) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
    fn unlock(
        &self,
        objects: &[zbus::zvariant::ObjectPath<'_>],
    ) -> zbus::Result<(Vec<zbus::zvariant::OwnedObjectPath>, zbus::zvariant::OwnedObjectPath)>;
}

#[zbus::proxy(interface = "org.freedesktop.Secret.Prompt", default_service = "org.freedesktop.secrets")]
trait SecretPrompt {
    fn prompt(&self, window_id: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    fn completed(&self, dismissed: bool, result: zbus::zvariant::Value<'_>) -> zbus::Result<()>;
}

/// The desktop's prompt to unlock the keyring, shown without waiting for an
/// answer: the keyring may get unlocked some other way meanwhile (the login
/// finishing). It is never dismissed from here: GNOME Keyring 50 aborts when
/// a prompt is dismissed after its keyring was unlocked otherwise. Answering
/// it is harmless then.
pub struct UnlockPrompt {
    answered: tokio::task::JoinHandle<()>,
}

impl UnlockPrompt {
    /// Show it; `None` if the keyring is unlocked already or has no prompt.
    pub async fn show() -> anyhow::Result<Option<UnlockPrompt>> {
        use futures::StreamExt;
        let conn = zbus::Connection::session().await?;
        let service = SecretServiceProxy::new(&conn).await?;
        let login = service.read_alias("default").await?;
        if login.as_str() == "/" {
            return Ok(None);
        }
        let (_, path) = service.unlock(&[login.as_ref()]).await?;
        if path.as_str() == "/" {
            return Ok(None);
        }
        let prompt = SecretPromptProxy::builder(&conn).path(path)?.build().await?;
        let mut completed = prompt.receive_completed().await?;
        prompt.prompt("").await?;
        let answered = tokio::spawn(async move {
            completed.next().await;
        });
        Ok(Some(UnlockPrompt { answered }))
    }

    /// Still on screen?
    pub fn is_open(&self) -> bool {
        !self.answered.is_finished()
    }
}

impl Drop for UnlockPrompt {
    fn drop(&mut self) {
        self.answered.abort();
    }
}

/// Synchronous save used from the token manager's persist hook (runs the
/// async save on the current runtime without blocking the caller).
pub fn persist_hook(account_id: String, email: String) -> od_graph::auth::PersistFn {
    std::sync::Arc::new(move |t: &TokenSet| {
        let (id, email, t) = (account_id.clone(), email.clone(), t.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                if let Err(e) = save(&id, &email, &t).await {
                    tracing::error!("failed to save refreshed tokens: {e}");
                }
            });
        }
    })
}
