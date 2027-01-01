//! Content-key acquisition for FairPlay Streaming.
//!
//! A key source turns `(adamId, skd://…)` into the AES content key and IV returned by
//! Apple's FPS endpoint. There is one implementation: [`FpsKeySource`], which builds
//! the SPC, signs the store request with SAP and unwraps the CKC.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use am_auth::store::StoreSession;
use am_auth::AuthError;
use parking_lot::Mutex;
use reqwest::Client;

use crate::error::{AppleError, Result};
use crate::session::SessionStore;

pub use am_auth::fps::ContentKey;

/// Provides FairPlay content keys.
#[async_trait::async_trait]
pub trait KeySource: Send + Sync {
    async fn key(&self, adam_id: &str, uri: &str) -> Result<ContentKey>;
    /// Short description for the diagnostics panel.
    fn describe(&self) -> String;
}

/// Gives another Store session in place of one that Apple has just refused.
#[async_trait::async_trait]
pub trait SessionRenewal: Send + Sync {
    /// `None` when there is no other one: only a new sign-in helps.
    async fn replace(&self, refused: &StoreSession) -> Option<StoreSession>;
}

/// How many sessions are tried after the first: the one saved for the cloud library,
/// and a fresh one if that is too old as well.
const RENEWALS: usize = 2;

/// Native FairPlay Streaming key source.
///
/// The store session lives in `session.json`; reading it on each request means a new
/// sign-in takes effect without rebuilding the services. The certificate bundle is
/// cached next to the session.
pub struct FpsKeySource {
    http: Client,
    session: SessionStore,
    cert_path: PathBuf,
    cert: tokio::sync::OnceCell<Vec<u8>>,
    renewal: Option<Arc<dyn SessionRenewal>>,
    /// The token of the saved session that Apple refused, with the session that took
    /// its place. A new sign-in saves another token and so ends this.
    replaced: Mutex<Option<(String, StoreSession)>>,
}

impl FpsKeySource {
    pub fn new(http: Client, session: SessionStore, cert_path: PathBuf) -> Self {
        Self {
            http,
            session,
            cert_path,
            cert: tokio::sync::OnceCell::new(),
            renewal: None,
            replaced: Mutex::new(None),
        }
    }

    pub fn with_renewal(mut self, renewal: Arc<dyn SessionRenewal>) -> Self {
        self.renewal = Some(renewal);
        self
    }

    /// Asks with the saved session and, when Apple says it has expired, with the one
    /// that replaces it.
    async fn ask<T, F>(
        &self,
        saved: &StoreSession,
        mut attempt: impl FnMut(StoreSession) -> F,
    ) -> std::result::Result<T, AuthError>
    where
        F: Future<Output = std::result::Result<T, AuthError>>,
    {
        let mut session = match &*self.replaced.lock() {
            Some((token, fresh)) if *token == saved.password_token => fresh.clone(),
            _ => saved.clone(),
        };
        for _ in 0..RENEWALS {
            let answer = attempt(session.clone()).await;
            let Err(AuthError::SessionExpired) = answer else {
                return answer;
            };
            let Some(renewal) = &self.renewal else {
                return answer;
            };
            tracing::info!("the Store session has expired, replacing it");
            let Some(fresh) = renewal.replace(&session).await else {
                return answer;
            };
            *self.replaced.lock() = Some((saved.password_token.clone(), fresh.clone()));
            session = fresh;
        }
        attempt(session).await
    }

    async fn certificate(&self) -> Result<Vec<u8>> {
        let cached = self
            .cert
            .get_or_try_init(|| async {
                if let Ok(bytes) = tokio::fs::read(&self.cert_path).await {
                    if !bytes.is_empty() {
                        return Ok::<Vec<u8>, AppleError>(bytes);
                    }
                }
                let bytes = am_auth::fps::fetch_certificate(&self.http)
                    .await
                    .map_err(|error| AppleError::KeySource(error.to_string()))?;
                if let Some(parent) = self.cert_path.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                let _ = tokio::fs::write(&self.cert_path, &bytes).await;
                Ok(bytes)
            })
            .await?;
        Ok(cached.clone())
    }
}

#[async_trait::async_trait]
impl KeySource for FpsKeySource {
    async fn key(&self, adam_id: &str, uri: &str) -> Result<ContentKey> {
        let session = self
            .session
            .load()
            .ok_or_else(|| AppleError::KeySource("no saved session: sign in".into()))?;
        // Refused like the store refuses a key, so that playback and downloads
        // take the web player's copy.
        if session.web_only {
            return Err(AppleError::KeyRefused("web access only".into()));
        }
        let store = session.store.as_ref().ok_or_else(|| {
            AppleError::KeySource("no Store session: sign in with email and password".into())
        })?;
        let data_dir =
            self.session.path().parent().ok_or_else(|| {
                AppleError::KeySource("unknown data folder of the session".into())
            })?;
        let store_text = tokio::fs::read_to_string(data_dir.join("store_device.json"))
            .await
            .map_err(|_| {
                AppleError::KeySource("the Store device state is missing: sign in".into())
            })?;
        let store_device = am_auth::adi::State::from_json(&store_text)
            .map_err(|error| AppleError::KeySource(format!("invalid Store state: {error}")))?;
        let windows_device = tokio::fs::read_to_string(data_dir.join("auth_device.json"))
            .await
            .ok()
            .and_then(|text| am_auth::adi::State::from_json(&text).ok());
        let cert = self.certificate().await?;
        let (store_device, windows_device, cert) = (&store_device, windows_device.as_ref(), &cert);
        self.ask(store, |store| async move {
            am_auth::fps::fetch_content_key(
                &self.http,
                store_device,
                windows_device,
                &store,
                cert,
                adam_id,
                uri,
            )
            .await
        })
        .await
        .map_err(|error| match error {
            AuthError::KeyRefused(message) => AppleError::KeyRefused(message),
            AuthError::SessionExpired => AppleError::SessionExpired,
            AuthError::Throttled {
                status,
                retry_after,
            } => AppleError::Busy {
                reason: format!("HTTP {status}"),
                retry_after,
            },
            other => AppleError::KeySource(other.to_string()),
        })
    }

    fn describe(&self) -> String {
        "native FairPlay (SPC/CKC)".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn web_access_sends_playback_to_the_web_player() {
        let dir = tempfile::tempdir().expect("folder");
        let store = SessionStore::new(dir.path().join("session.json"));
        let mut session = crate::session::Session::new("user", "developer");
        session.web_only = true;
        store.save(&session).expect("saved");
        let source = FpsKeySource::new(Client::new(), store, dir.path().join("cert.der"));
        let answer = source.key("1", "skd://song").await;
        assert!(matches!(answer, Err(AppleError::KeyRefused(_))));
    }

    fn store(token: &str) -> StoreSession {
        StoreSession::new("guid", "1", token, "143450-2,31")
    }

    /// Gives its sessions one after the other, noting which ones were refused.
    struct Renewals {
        left: Mutex<Vec<&'static str>>,
        refused: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl SessionRenewal for Renewals {
        async fn replace(&self, refused: &StoreSession) -> Option<StoreSession> {
            self.refused.lock().push(refused.password_token.clone());
            self.left.lock().pop().map(store)
        }
    }

    fn source_with(left: &[&'static str]) -> (FpsKeySource, Arc<Renewals>) {
        let renewals = Arc::new(Renewals {
            left: Mutex::new(left.iter().rev().copied().collect()),
            refused: Mutex::default(),
        });
        let source = FpsKeySource::new(
            Client::new(),
            SessionStore::new(PathBuf::from("missing.json")),
            PathBuf::from("cert.der"),
        )
        .with_renewal(renewals.clone());
        (source, renewals)
    }

    /// The tokens a request was made with, when Apple accepts only `good`.
    async fn asked(source: &FpsKeySource, saved: &str, good: &str) -> (Vec<String>, bool) {
        let tokens = Mutex::new(Vec::new());
        let answer = source
            .ask(&store(saved), |session| {
                tokens.lock().push(session.password_token.clone());
                let accepted = session.password_token == good;
                async move { accepted.then_some(()).ok_or(AuthError::SessionExpired) }
            })
            .await;
        assert!(matches!(answer, Ok(()) | Err(AuthError::SessionExpired)));
        (tokens.into_inner(), answer.is_ok())
    }

    #[tokio::test]
    async fn an_expired_session_is_renewed_and_the_new_one_is_kept() {
        let (source, renewals) = source_with(&["stale", "fresh"]);
        let (tokens, accepted) = asked(&source, "old", "fresh").await;
        assert_eq!(tokens, ["old", "stale", "fresh"]);
        assert!(accepted);
        assert_eq!(*renewals.refused.lock(), ["old", "stale"]);
        // The next song does not ask with the old one again.
        assert_eq!(asked(&source, "old", "fresh").await.0, ["fresh"]);
        // A new sign-in comes before the session that replaced the last one.
        assert_eq!(asked(&source, "signed", "signed").await.0, ["signed"]);
    }

    #[tokio::test]
    async fn without_another_session_the_refusal_is_final() {
        let (source, _) = source_with(&[]);
        assert_eq!(
            asked(&source, "old", "fresh").await,
            (vec!["old".into()], false)
        );
        let (source, _) = source_with(&["a", "b", "c"]);
        let (tokens, accepted) = asked(&source, "old", "fresh").await;
        assert_eq!(tokens, ["old", "a", "b"]);
        assert!(!accepted);
    }

    #[tokio::test]
    async fn a_cached_certificate_is_read_back() {
        let dir = tempfile::tempdir().expect("folder");
        let cert_path = dir.path().join("cert.der");
        tokio::fs::write(&cert_path, b"certificate")
            .await
            .expect("written");
        let source = FpsKeySource::new(
            Client::new(),
            SessionStore::new(dir.path().join("session.json")),
            cert_path,
        );
        assert_eq!(source.certificate().await.expect("cert"), b"certificate");
    }

    #[test]
    fn key_source_describes_itself() {
        let source = FpsKeySource::new(
            Client::new(),
            SessionStore::new(PathBuf::from("missing.json")),
            PathBuf::from("cert.der"),
        );
        assert!(source.describe().contains("FairPlay"));
    }
}
