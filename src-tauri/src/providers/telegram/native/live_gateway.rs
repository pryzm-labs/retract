use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex as SyncMutex, RwLock as SyncRwLock,
        atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use cleaner_domain::{
    ChatCapabilities, ChatKind, ChatRole, ChatSummary, ContentKind, ConversationState,
    DeletionReach, MessageSnapshot, detect_sensitive_data,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use retract_domain::{ErrorCode, SafeError};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    error::AppError,
    persistence::FoundationStore,
    providers::telegram::{
        identity::{
            IdentityVerificationStatus, SessionBinding, TelegramAccountProfile,
            VerifiedTelegramIdentity,
        },
        locators::TelegramEnvironment,
        model::{AuthSnapshot, AuthStage, CatalogProgress, MessageDirection, SearchRequest},
    },
};

use crate::providers::ports::{SearchCompletion, SearchPage};

use super::{
    ports::{GatewayInfo, TelegramConnectionIo, TelegramMutation, TelegramRead, TelegramSession},
    tdjson::TdJsonClient,
};

pub const SUPPORTED_TDLIB_VERSION: &str = "1.8.64";
const CHAT_SUMMARY_CONCURRENCY: usize = 12;
const CHAT_CLEANUP_MESSAGE_LIMIT: usize = 100_001;
const MESSAGE_MAPPING_CONCURRENCY: usize = 12;
const TDLIB_SEARCH_MAX_PAGES: usize = 2_000;
const CATALOG_IDLE: u8 = 0;
const CATALOG_DISCOVERING: u8 = 1;
const CATALOG_LOADING: u8 = 2;
const CATALOG_READY: u8 = 3;

pub struct LiveGatewayConfig {
    pub api_id: i32,
    pub api_hash: Zeroizing<String>,
    pub data_directory: PathBuf,
    pub database_key: Zeroizing<[u8; 32]>,
    pub use_test_dc: bool,
}

impl LiveGatewayConfig {
    pub fn new(
        api_id: i32,
        api_hash: Zeroizing<String>,
        use_test_dc: bool,
        data_directory: PathBuf,
        database_key: [u8; 32],
    ) -> Self {
        Self {
            api_id,
            api_hash,
            data_directory,
            database_key: Zeroizing::new(database_key),
            use_test_dc,
        }
    }
}

pub struct LiveGateway {
    client: TdJsonClient,
    config: LiveGatewayConfig,
    auth: SyncRwLock<AuthSnapshot>,
    account_label: SyncRwLock<String>,
    own_user_id: AtomicI64,
    identity: SyncMutex<IdentityState>,
    session_binding: Arc<SessionBinding>,
    identity_store: Option<Arc<FoundationStore>>,
    #[cfg(test)]
    identity_attempt_completed: tokio::sync::broadcast::Sender<Uuid>,
    sender_names: RwLock<HashMap<(bool, i64), String>>,
    chat_kinds: RwLock<HashMap<i64, ChatKind>>,
    catalog_loaded: AtomicBool,
    search_generation: tokio::sync::watch::Sender<u64>,
    version_compatible: AtomicBool,
    catalog_load_lock: Mutex<()>,
    chat_summary_cache: RwLock<Option<Vec<ChatSummary>>>,
    chat_summary_load_lock: Mutex<()>,
    dirty_chat_summaries: Mutex<HashSet<i64>>,
    group_chat_ids: RwLock<HashMap<(bool, i64), i64>>,
    catalog_phase: AtomicU8,
    catalog_total: AtomicUsize,
    catalog_processed: AtomicUsize,
}

#[derive(Debug, Default)]
struct IdentityState {
    authorization_ready: bool,
    generation: Option<Uuid>,
    verified: Option<VerifiedTelegramIdentity>,
    verification_status: IdentityVerificationStatus,
}

impl LiveGateway {
    #[cfg(test)]
    pub fn connect(config: LiveGatewayConfig) -> Result<Arc<Self>, AppError> {
        Self::connect_with_optional_identity_store(config, None)
    }

    pub fn connect_with_identity_store(
        config: LiveGatewayConfig,
        store: Arc<FoundationStore>,
    ) -> Result<Arc<Self>, AppError> {
        Self::connect_with_optional_identity_store(config, Some(store))
    }

    fn connect_with_optional_identity_store(
        config: LiveGatewayConfig,
        identity_store: Option<Arc<FoundationStore>>,
    ) -> Result<Arc<Self>, AppError> {
        std::fs::create_dir_all(config.data_directory.join("database"))?;
        std::fs::create_dir_all(config.data_directory.join("files"))?;
        let client = TdJsonClient::load()?;
        let gateway = Arc::new(Self {
            client,
            config,
            auth: SyncRwLock::new(AuthSnapshot {
                stage: AuthStage::Initializing,
                hint: Some("Starting the local Telegram engine…".into()),
                qr_link: None,
            }),
            account_label: SyncRwLock::new("Telegram account".into()),
            own_user_id: AtomicI64::new(0),
            identity: SyncMutex::new(IdentityState::default()),
            session_binding: Arc::new(SessionBinding::default()),
            identity_store,
            #[cfg(test)]
            identity_attempt_completed: tokio::sync::broadcast::channel(16).0,
            sender_names: RwLock::new(HashMap::new()),
            chat_kinds: RwLock::new(HashMap::new()),
            catalog_loaded: AtomicBool::new(false),
            search_generation: tokio::sync::watch::channel(0).0,
            version_compatible: AtomicBool::new(false),
            catalog_load_lock: Mutex::new(()),
            chat_summary_cache: RwLock::new(None),
            chat_summary_load_lock: Mutex::new(()),
            dirty_chat_summaries: Mutex::new(HashSet::new()),
            group_chat_ids: RwLock::new(HashMap::new()),
            catalog_phase: AtomicU8::new(CATALOG_IDLE),
            catalog_total: AtomicUsize::new(0),
            catalog_processed: AtomicUsize::new(0),
        });
        Self::start_update_loop(&gateway);
        let initial = Arc::clone(&gateway);
        tauri::async_runtime::spawn(async move {
            let version = initial
                .client
                .request(json!({ "@type": "getOption", "name": "version" }))
                .await;
            match version {
                Ok(value)
                    if value.get("value").and_then(Value::as_str)
                        == Some(SUPPORTED_TDLIB_VERSION) =>
                {
                    initial.version_compatible.store(true, Ordering::Release);
                }
                Ok(value) => {
                    let found = value
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    initial.set_auth(
                        AuthStage::Error,
                        Some(&format!(
                            "Unsupported TDLib version {found}; Retract requires {SUPPORTED_TDLIB_VERSION}."
                        )),
                        None,
                    );
                    return;
                }
                Err(error) => {
                    initial.set_auth_error(error);
                    return;
                }
            }
            match initial
                .client
                .request(json!({ "@type": "getAuthorizationState" }))
                .await
            {
                Ok(state) => initial.process_authorization_state(&state).await,
                Err(error) => initial.set_auth_error(error),
            }
        });
        Ok(gateway)
    }

    #[cfg(test)]
    fn connect_scripted(
        config: LiveGatewayConfig,
        client: TdJsonClient,
        initial_identity: Option<VerifiedTelegramIdentity>,
        identity_store: Option<Arc<FoundationStore>>,
        query_initial_authorization: bool,
    ) -> Arc<Self> {
        let session_binding = Arc::new(SessionBinding::default());
        if let Some(identity) = &initial_identity {
            session_binding
                .begin_generation(identity.session_generation)
                .expect("explicit scripted identity has a valid generation");
        }
        let initial_user_id = initial_identity
            .as_ref()
            .map_or(0, |identity| identity.user_id);
        let initially_ready = initial_identity.is_some();
        let gateway = Arc::new(Self {
            client,
            config,
            auth: SyncRwLock::new(if initially_ready {
                AuthSnapshot::ready()
            } else {
                AuthSnapshot {
                    stage: AuthStage::Initializing,
                    hint: Some("Starting the local Telegram engine…".into()),
                    qr_link: None,
                }
            }),
            account_label: SyncRwLock::new("Synthetic Telegram account".into()),
            own_user_id: AtomicI64::new(initial_user_id),
            identity: SyncMutex::new(IdentityState {
                authorization_ready: initially_ready,
                generation: initial_identity
                    .as_ref()
                    .map(|identity| identity.session_generation),
                verified: initial_identity,
                verification_status: if initially_ready {
                    IdentityVerificationStatus::Ready
                } else {
                    IdentityVerificationStatus::Unavailable
                },
            }),
            session_binding,
            identity_store,
            identity_attempt_completed: tokio::sync::broadcast::channel(16).0,
            sender_names: RwLock::new(HashMap::new()),
            chat_kinds: RwLock::new(HashMap::new()),
            catalog_loaded: AtomicBool::new(false),
            search_generation: tokio::sync::watch::channel(0).0,
            version_compatible: AtomicBool::new(true),
            catalog_load_lock: Mutex::new(()),
            chat_summary_cache: RwLock::new(None),
            chat_summary_load_lock: Mutex::new(()),
            dirty_chat_summaries: Mutex::new(HashSet::new()),
            group_chat_ids: RwLock::new(HashMap::new()),
            catalog_phase: AtomicU8::new(CATALOG_IDLE),
            catalog_total: AtomicUsize::new(0),
            catalog_processed: AtomicUsize::new(0),
        });
        Self::start_update_loop(&gateway);
        if query_initial_authorization {
            let initial = Arc::clone(&gateway);
            tauri::async_runtime::spawn(async move {
                match initial
                    .client
                    .request(json!({ "@type": "getAuthorizationState" }))
                    .await
                {
                    Ok(state) => initial.process_authorization_state(&state).await,
                    Err(error) => initial.set_auth_error(error),
                }
            });
        }
        gateway
    }

    fn start_update_loop(gateway: &Arc<Self>) {
        let mut updates = gateway.client.subscribe();
        let weak = Arc::downgrade(gateway);
        tauri::async_runtime::spawn(async move {
            loop {
                let update = match updates.recv().await {
                    Ok(update) => update,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let Some(gateway) = weak.upgrade() else { break };
                let update_type = update.get("@type").and_then(Value::as_str);
                if update_type == Some("updateAuthorizationState")
                    && let Some(state) = update.get("authorization_state")
                {
                    gateway.process_authorization_state(state).await;
                } else if matches!(
                    update_type,
                    Some(
                        "updateNewChat"
                            | "updateChatTitle"
                            | "updateChatPosition"
                            | "updateChatLastMessage"
                            | "updateChatAddedToList"
                            | "updateChatRemovedFromList"
                            | "updateChatPermissions"
                            | "updateDeleteMessages"
                    )
                ) {
                    let chat_id = if update_type == Some("updateNewChat") {
                        value_i64(update.pointer("/chat/id"))
                    } else {
                        value_i64(update.get("chat_id"))
                    };
                    if let Some(chat_id) = chat_id {
                        gateway.mark_chat_summary_dirty(chat_id).await;
                    }
                } else if update_type == Some("updateBasicGroup") {
                    if let Some(group_id) = value_i64(update.pointer("/basic_group/id")) {
                        gateway.mark_group_summary_dirty(false, group_id).await;
                    }
                } else if update_type == Some("updateSupergroup")
                    && let Some(group_id) = value_i64(update.pointer("/supergroup/id"))
                {
                    gateway.mark_group_summary_dirty(true, group_id).await;
                }
            }
        });
    }

    async fn process_authorization_state(self: &Arc<Self>, state: &Value) {
        if !self.version_compatible.load(Ordering::Acquire) {
            return;
        }
        let kind = state
            .get("@type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if kind != "authorizationStateReady" {
            self.invalidate_identity();
        }
        match kind {
            "authorizationStateWaitTdlibParameters" => {
                self.set_auth(AuthStage::Initializing, Some("Opening the encrypted local message database…"), None);
                let parameters = json!({
                    "@type": "setTdlibParameters",
                    "use_test_dc": self.config.use_test_dc,
                    "database_directory": self.config.data_directory.join("database").to_string_lossy(),
                    "files_directory": self.config.data_directory.join("files").to_string_lossy(),
                    "database_encryption_key": BASE64.encode(self.config.database_key.as_ref()),
                    "use_file_database": true,
                    "use_chat_info_database": true,
                    "use_message_database": true,
                    "use_secret_chats": true,
                    "api_id": self.config.api_id,
                    "api_hash": self.config.api_hash.as_str(),
                    "system_language_code": "en-US",
                    "device_model": "Mac",
                    "system_version": std::env::consts::OS,
                    "application_version": env!("CARGO_PKG_VERSION")
                });
                if let Err(error) = self.client.request(parameters).await {
                    self.set_auth_error(error);
                }
            }
            "authorizationStateWaitPhoneNumber" => self.set_auth(
                AuthStage::WaitingForPhone,
                Some("Scan a QR code with Telegram on another device, or enter your phone number."),
                None,
            ),
            "authorizationStateWaitEmailAddress" => self.set_auth(
                AuthStage::WaitingForEmailAddress,
                Some("Telegram requires an email address for this sign-in."),
                None,
            ),
            "authorizationStateWaitEmailCode" => self.set_auth(
                AuthStage::WaitingForEmailCode,
                state.get("code_info").and_then(|info| info.get("email_address_pattern")).and_then(Value::as_str),
                None,
            ),
            "authorizationStateWaitCode" => self.set_auth(
                AuthStage::WaitingForCode,
                Some("Enter the sign-in code Telegram sent to your other session, SMS, or email."),
                None,
            ),
            "authorizationStateWaitPassword" => self.set_auth(
                AuthStage::WaitingForPassword,
                state.get("password_hint").and_then(Value::as_str),
                None,
            ),
            "authorizationStateWaitOtherDeviceConfirmation" => self.set_auth(
                AuthStage::WaitingForOtherDevice,
                Some("Scan this code from Telegram → Settings → Devices → Link Desktop Device."),
                state.get("link").and_then(Value::as_str),
            ),
            "authorizationStateReady" => {
                self.set_auth(AuthStage::Ready, None, None);
                if let Some(generation) = self.begin_identity_generation() {
                    self.catalog_loaded.store(false, Ordering::Release);
                    self.invalidate_chat_summary_cache().await;
                    self.spawn_identity_verification(generation);
                }
            }
            "authorizationStateLoggingOut" | "authorizationStateClosing" => self.set_auth(
                AuthStage::LoggingOut,
                Some("Closing the encrypted Telegram session…"),
                None,
            ),
            "authorizationStateClosed" => self.set_auth(AuthStage::Closed, Some("The Telegram session is closed."), None),
            "authorizationStateWaitRegistration" => self.set_auth(
                AuthStage::Error,
                Some("Retract only signs in to existing accounts; finish registration in an official Telegram app."),
                None,
            ),
            "authorizationStateWaitPremiumPurchase" => self.set_auth(
                AuthStage::Error,
                Some("Telegram requires an account action that Retract cannot complete. Use an official client, then retry."),
                None,
            ),
            _ => self.set_auth(AuthStage::Error, Some("TDLib returned an unsupported authorization state."), None),
        }
    }

    fn begin_identity_generation(&self) -> Option<Uuid> {
        let mut identity = self.identity.lock().ok()?;
        if identity.authorization_ready {
            return None;
        }
        let generation = Uuid::new_v4();
        identity.authorization_ready = true;
        identity.generation = Some(generation);
        identity.verified = None;
        identity.verification_status = IdentityVerificationStatus::Pending;
        if self.session_binding.begin_generation(generation).is_err() {
            identity.verification_status = IdentityVerificationStatus::Failed {
                diagnostic: SafeError {
                    code: ErrorCode::IdentityUnavailable,
                    retry_at: None,
                },
            };
            return None;
        }
        Some(generation)
    }

    fn spawn_identity_verification(self: &Arc<Self>, generation: Uuid) {
        let gateway = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            #[cfg(test)]
            let completed = gateway.identity_attempt_completed.clone();
            gateway.verify_ready_identity(generation).await;
            #[cfg(test)]
            let _ = completed.send(generation);
        });
    }

    pub fn identity_verification_status(&self) -> IdentityVerificationStatus {
        self.identity.lock().map_or_else(
            |_| IdentityVerificationStatus::Failed {
                diagnostic: SafeError {
                    code: ErrorCode::IdentityUnavailable,
                    retry_at: None,
                },
            },
            |identity| identity.verification_status.clone(),
        )
    }

    /// Retry only a failed verification in the current authenticated session.
    /// Repeated requests while pending or ready are idempotent; no new session
    /// generation, catalog refresh, connection replacement or reauth is needed.
    pub fn retry_identity_verification(self: &Arc<Self>) -> Result<(), SafeError> {
        let generation = {
            let mut identity = self.identity.lock().map_err(|_| SafeError {
                code: ErrorCode::IdentityUnavailable,
                retry_at: None,
            })?;
            let generation = identity
                .generation
                .filter(|_| identity.authorization_ready)
                .ok_or(SafeError {
                    code: ErrorCode::AuthenticationRequired,
                    retry_at: None,
                })?;
            if !matches!(
                identity.verification_status,
                IdentityVerificationStatus::Failed { .. }
            ) {
                return Ok(());
            }
            self.session_binding
                .begin_generation(generation)
                .map_err(|_| SafeError {
                    code: ErrorCode::IdentityUnavailable,
                    retry_at: None,
                })?;
            identity.verification_status = IdentityVerificationStatus::Pending;
            generation
        };
        self.spawn_identity_verification(generation);
        Ok(())
    }

    fn fail_identity_verification(&self, generation: Uuid, code: ErrorCode) {
        if let Ok(mut identity) = self.identity.lock()
            && identity.authorization_ready
            && identity.generation == Some(generation)
        {
            identity.verification_status = IdentityVerificationStatus::Failed {
                diagnostic: SafeError {
                    code,
                    retry_at: None,
                },
            };
        }
    }

    fn invalidate_identity(&self) {
        if let Ok(mut identity) = self.identity.lock() {
            identity.authorization_ready = false;
            identity.generation = None;
            identity.verified = None;
            identity.verification_status = IdentityVerificationStatus::Unavailable;
        }
        self.session_binding.invalidate();
        self.own_user_id.store(0, Ordering::Release);
        if let Ok(mut label) = self.account_label.write() {
            *label = "Telegram account".into();
        }
    }

    async fn verify_ready_identity(self: Arc<Self>, generation: Uuid) {
        let Ok(me) = self.client.request(json!({ "@type": "getMe" })).await else {
            self.fail_identity_verification(generation, ErrorCode::IdentityUnavailable);
            return;
        };
        if me.get("@type").and_then(Value::as_str) != Some("user") {
            self.fail_identity_verification(generation, ErrorCode::IdentityUnavailable);
            return;
        }
        let Some(user_id) = value_i64(me.get("id")) else {
            self.fail_identity_verification(generation, ErrorCode::IdentityUnavailable);
            return;
        };
        if me
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| id != user_id.to_string())
        {
            self.fail_identity_verification(generation, ErrorCode::IdentityUnavailable);
            return;
        }
        let environment = if self.config.use_test_dc {
            TelegramEnvironment::Test
        } else {
            TelegramEnvironment::Production
        };
        let Ok(verified) = VerifiedTelegramIdentity::new(environment, user_id, generation) else {
            self.fail_identity_verification(generation, ErrorCode::IdentityUnavailable);
            return;
        };
        if !self.identity_generation_is_current(generation) {
            return;
        }

        let display_name = match display_user_name(&me) {
            name if !name.is_empty() => name,
            _ => "Telegram account".into(),
        };
        let username = me
            .pointer("/usernames/active_usernames/0")
            .and_then(Value::as_str)
            .filter(|username| !username.is_empty())
            .map(str::to_owned);
        if let Some(store) = &self.identity_store
            && self
                .session_binding
                .publish(
                    store,
                    &verified,
                    &TelegramAccountProfile {
                        display_name: display_name.clone(),
                        username,
                    },
                )
                .is_err()
        {
            self.fail_identity_verification(generation, ErrorCode::StatePersistenceFailed);
            return;
        }
        let Ok(mut identity) = self.identity.lock() else {
            return;
        };
        if !identity.authorization_ready || identity.generation != Some(generation) {
            return;
        }
        identity.verified = Some(verified);
        identity.verification_status = IdentityVerificationStatus::Ready;
        self.own_user_id.store(user_id, Ordering::Release);
        if let Ok(mut label) = self.account_label.write() {
            *label = display_name;
        }
    }

    fn identity_generation_is_current(&self, generation: Uuid) -> bool {
        self.identity.lock().is_ok_and(|identity| {
            identity.authorization_ready && identity.generation == Some(generation)
        })
    }

    pub fn active_context(&self) -> Option<retract_domain::ActiveContext> {
        self.session_binding.current()
    }

    pub(crate) fn session_binding(&self) -> Arc<SessionBinding> {
        self.session_binding.clone()
    }

    fn set_auth(&self, stage: AuthStage, hint: Option<&str>, qr_link: Option<&str>) {
        if let Ok(mut auth) = self.auth.write() {
            *auth = AuthSnapshot {
                stage,
                hint: hint.map(str::to_owned),
                qr_link: qr_link.map(str::to_owned),
            };
        }
    }

    fn set_auth_error(&self, error: AppError) {
        let message = match error {
            AppError::Gateway(message) => format!("Telegram sign-in failed: {message}"),
            _ => "The local Telegram engine could not be initialized.".into(),
        };
        self.set_auth(AuthStage::Error, Some(&message), None);
    }

    fn is_ready(&self) -> bool {
        self.auth
            .read()
            .is_ok_and(|auth| auth.stage == AuthStage::Ready)
            && self.verified_identity().is_some()
    }

    fn ensure_ready(&self) -> Result<(), AppError> {
        self.is_ready()
            .then_some(())
            .ok_or_else(|| AppError::Gateway("AUTHORIZATION_REQUIRED".into()))
    }

    async fn load_catalog(&self) -> Result<(), AppError> {
        if self.catalog_loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.catalog_load_lock.lock().await;
        if self.catalog_loaded.load(Ordering::Acquire) {
            return Ok(());
        }
        futures_util::future::try_join(
            self.load_chat_list(json!({ "@type": "chatListMain" })),
            self.load_chat_list(json!({ "@type": "chatListArchive" })),
        )
        .await?;
        self.catalog_loaded.store(true, Ordering::Release);
        Ok(())
    }

    async fn load_chat_list(&self, chat_list: Value) -> Result<(), AppError> {
        for _ in 0..100 {
            match self
                .client
                .request(json!({
                    "@type": "loadChats",
                    "chat_list": chat_list,
                    "limit": 100
                }))
                .await
            {
                Ok(_) => continue,
                Err(AppError::Gateway(message)) if message.starts_with("404 ") => break,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn chat_summaries(&self) -> Result<Vec<ChatSummary>, AppError> {
        if self.chat_summary_cache.read().await.is_some() {
            self.refresh_dirty_chat_summaries().await?;
            if let Some(cached) = self.chat_summary_cache.read().await.as_ref() {
                return Ok(cached.clone());
            }
        }
        let _guard = self.chat_summary_load_lock.lock().await;
        if self.chat_summary_cache.read().await.is_some() {
            self.refresh_dirty_chat_summaries().await?;
            if let Some(cached) = self.chat_summary_cache.read().await.as_ref() {
                return Ok(cached.clone());
            }
        }
        self.dirty_chat_summaries.lock().await.clear();
        self.group_chat_ids.write().await.clear();
        self.catalog_total.store(0, Ordering::Release);
        self.catalog_processed.store(0, Ordering::Release);
        self.catalog_phase
            .store(CATALOG_DISCOVERING, Ordering::Release);
        self.load_catalog().await?;
        let mut ids = Vec::new();
        for list in [Value::Null, json!({ "@type": "chatListArchive" })] {
            let response = self
                .client
                .request(json!({
                    "@type": "getChats",
                    "chat_list": list,
                    "limit": 10000
                }))
                .await?;
            for id in response
                .get("chat_ids")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(id) = value_i64(Some(id)) {
                    ids.push(id)
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        self.catalog_total.store(ids.len(), Ordering::Release);
        self.catalog_phase.store(CATALOG_LOADING, Ordering::Release);
        let mut summaries = stream::iter(ids)
            .map(|id| async move {
                let chat = self.request_chat(id).await?;
                let summary = self.map_chat(&chat).await?;
                self.catalog_processed.fetch_add(1, Ordering::AcqRel);
                Ok::<ChatSummary, AppError>(summary)
            })
            .buffer_unordered(CHAT_SUMMARY_CONCURRENCY)
            .try_collect::<Vec<_>>()
            .await?;
        let mut kind_cache = HashMap::new();
        for summary in &summaries {
            kind_cache.insert(summary.id, summary.kind);
        }
        summaries.sort_by_key(|chat| chat.title.to_lowercase());
        *self.chat_kinds.write().await = kind_cache;
        *self.chat_summary_cache.write().await = Some(summaries.clone());
        self.catalog_phase.store(CATALOG_READY, Ordering::Release);
        Ok(summaries)
    }

    async fn invalidate_chat_summary_cache(&self) {
        *self.chat_summary_cache.write().await = None;
        self.dirty_chat_summaries.lock().await.clear();
        self.catalog_total.store(0, Ordering::Release);
        self.catalog_processed.store(0, Ordering::Release);
        self.catalog_phase.store(CATALOG_IDLE, Ordering::Release);
    }

    fn catalog_progress_snapshot(&self) -> CatalogProgress {
        let phase = match self.catalog_phase.load(Ordering::Acquire) {
            CATALOG_DISCOVERING => "discovering",
            CATALOG_LOADING => "loading",
            CATALOG_READY => "ready",
            _ => "idle",
        };
        CatalogProgress {
            phase,
            total: self.catalog_total.load(Ordering::Acquire),
            processed: self.catalog_processed.load(Ordering::Acquire),
        }
    }

    async fn mark_chat_summary_dirty(&self, chat_id: i64) {
        if self.chat_summary_cache.read().await.is_some() {
            self.dirty_chat_summaries.lock().await.insert(chat_id);
        }
    }

    async fn mark_group_summary_dirty(&self, supergroup: bool, group_id: i64) {
        let mut chat_id = self
            .group_chat_ids
            .read()
            .await
            .get(&(supergroup, group_id))
            .copied();
        if chat_id.is_none() {
            let request = if supergroup {
                json!({
                    "@type": "createSupergroupChat",
                    "supergroup_id": group_id,
                    "force": false
                })
            } else {
                json!({
                    "@type": "createBasicGroupChat",
                    "basic_group_id": group_id,
                    "force": false
                })
            };
            chat_id = self
                .client
                .request(request)
                .await
                .ok()
                .and_then(|chat| value_i64(chat.get("id")));
            if let Some(chat_id) = chat_id {
                self.group_chat_ids
                    .write()
                    .await
                    .insert((supergroup, group_id), chat_id);
            }
        }
        if let Some(chat_id) = chat_id {
            self.mark_chat_summary_dirty(chat_id).await;
        } else if self.chat_summary_cache.read().await.is_some() {
            // Preserve correctness if TDLib cannot resolve an unexpected group.
            // The normal path above repairs the one missing group mapping without
            // rebuilding the catalog.
            self.invalidate_chat_summary_cache().await;
        }
    }

    async fn apply_chat_summary_updates(&self, updates: Vec<(i64, Option<ChatSummary>)>) {
        let mut cache = self.chat_summary_cache.write().await;
        let Some(summaries) = cache.as_mut() else {
            drop(cache);
            let mut kinds = self.chat_kinds.write().await;
            for (chat_id, replacement) in updates {
                if let Some(summary) = replacement {
                    kinds.insert(chat_id, summary.kind);
                } else {
                    kinds.remove(&chat_id);
                }
            }
            return;
        };
        for (chat_id, replacement) in updates {
            summaries.retain(|chat| chat.id != chat_id);
            if let Some(summary) = replacement {
                summaries.push(summary);
            }
        }
        summaries.sort_by_key(|chat| chat.title.to_lowercase());
        let kind_cache = summaries.iter().map(|chat| (chat.id, chat.kind)).collect();
        let count = summaries.len();
        drop(cache);
        *self.chat_kinds.write().await = kind_cache;
        self.catalog_total.store(count, Ordering::Release);
        self.catalog_processed.store(count, Ordering::Release);
        self.catalog_phase.store(CATALOG_READY, Ordering::Release);
    }

    async fn refresh_dirty_chat_summaries(&self) -> Result<(), AppError> {
        let ids: Vec<_> = self.dirty_chat_summaries.lock().await.drain().collect();
        if ids.is_empty() {
            return Ok(());
        }

        let retry_ids = ids.clone();
        let updates = stream::iter(ids)
            .map(|chat_id| async move {
                let chat = match self.request_chat(chat_id).await {
                    Ok(chat) => chat,
                    Err(AppError::Gateway(message)) if message.starts_with("404 ") => {
                        return Ok((chat_id, None));
                    }
                    Err(error) => return Err(error),
                };
                if !chat_is_in_catalog(&chat) {
                    return Ok((chat_id, None));
                }
                self.map_chat(&chat)
                    .await
                    .map(|summary| (chat_id, Some(summary)))
            })
            .buffer_unordered(CHAT_SUMMARY_CONCURRENCY)
            .try_collect::<Vec<_>>()
            .await;
        let updates = match updates {
            Ok(updates) => updates,
            Err(error) => {
                self.dirty_chat_summaries.lock().await.extend(retry_ids);
                return Err(error);
            }
        };

        self.apply_chat_summary_updates(updates).await;
        Ok(())
    }

    async fn request_chat(&self, chat_id: i64) -> Result<Value, AppError> {
        let chat = self
            .client
            .request(json!({ "@type": "getChat", "chat_id": chat_id }))
            .await?;
        require_matching_response_id(&chat, chat_id, "getChat.id")?;
        Ok(chat)
    }

    async fn map_chat(&self, chat: &Value) -> Result<ChatSummary, AppError> {
        let id = required_i64(chat.get("id"), "chat.id")?;
        let raw_title = chat
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled chat")
            .to_owned();
        let archived = chat
            .get("positions")
            .and_then(Value::as_array)
            .is_some_and(|positions| {
                positions.iter().any(|position| {
                    position.pointer("/list/@type").and_then(Value::as_str)
                        == Some("chatListArchive")
                })
            });
        let type_value = chat
            .get("type")
            .ok_or_else(|| AppError::Gateway("TDLIB_CHAT_TYPE_MISSING".into()))?;
        let type_name = type_value
            .get("@type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let clearable = chat
            .get("can_be_deleted_for_all_users")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let removable_for_self = chat
            .get("can_be_deleted_only_for_self")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut group_lookup = None;
        let (kind, member_count, role, can_delete_others, can_leave_chat) = match type_name {
            "chatTypePrivate" => (ChatKind::Direct, None, ChatRole::Member, false, false),
            "chatTypeSecret" => (ChatKind::Secret, None, ChatRole::Member, false, false),
            "chatTypeBasicGroup" => {
                let group_id = required_i64(type_value.get("basic_group_id"), "basic_group_id")?;
                group_lookup = Some((false, group_id));
                let group = self
                    .client
                    .request(json!({ "@type": "getBasicGroup", "basic_group_id": group_id }))
                    .await?;
                require_matching_response_id(&group, group_id, "getBasicGroup.id")?;
                let (role, delete, can_leave) = role_from_status(group.get("status"));
                (
                    ChatKind::BasicGroup,
                    value_u32(group.get("member_count")),
                    role,
                    delete,
                    can_leave,
                )
            }
            "chatTypeSupergroup" => {
                let group_id = required_i64(type_value.get("supergroup_id"), "supergroup_id")?;
                group_lookup = Some((true, group_id));
                let group = self
                    .client
                    .request(json!({ "@type": "getSupergroup", "supergroup_id": group_id }))
                    .await?;
                require_matching_response_id(&group, group_id, "getSupergroup.id")?;
                let is_channel = group
                    .get("is_channel")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let (role, delete, can_leave) = role_from_status(group.get("status"));
                (
                    if is_channel {
                        ChatKind::Channel
                    } else {
                        ChatKind::Supergroup
                    },
                    value_u32(group.get("member_count")),
                    role,
                    delete,
                    can_leave,
                )
            }
            _ => return Err(AppError::Gateway("TDLIB_UNKNOWN_CHAT_TYPE".into())),
        };
        let title = if raw_title.trim().is_empty() {
            match kind {
                ChatKind::Direct => "Deleted account".into(),
                ChatKind::Secret => "Deleted secret chat".into(),
                _ => "Untitled chat".into(),
            }
        } else {
            raw_title
        };
        if let Some(group_lookup) = group_lookup {
            self.group_chat_ids.write().await.insert(group_lookup, id);
        }
        let can_delete_group = clearable
            && role == ChatRole::Owner
            && matches!(kind, ChatKind::BasicGroup | ChatKind::Supergroup);
        let can_delete_by_sender = kind == ChatKind::Supergroup && can_delete_others;
        let conversation_state = self.conversation_state(chat, id, kind, role).await;
        Ok(ChatSummary {
            id,
            title,
            kind,
            archived,
            member_count,
            conversation_state,
            capabilities: ChatCapabilities {
                role,
                can_delete_others,
                can_clear_for_everyone: clearable,
                can_remove_for_self: removable_for_self,
                can_delete_group,
                can_delete_by_sender,
                can_leave_chat,
            },
            avatar_seed: id.unsigned_abs().wrapping_mul(31) as u8,
        })
    }

    async fn conversation_state(
        &self,
        chat: &Value,
        chat_id: i64,
        kind: ChatKind,
        role: ChatRole,
    ) -> ConversationState {
        if kind == ChatKind::Channel {
            return ConversationState::Unknown;
        }

        let last_message = if let Some(message) = chat
            .get("last_message")
            .filter(|message| !message.is_null())
        {
            Some(message.clone())
        } else {
            let history = match self
                .client
                .request(json!({
                    "@type": "getChatHistory",
                    "chat_id": chat_id,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 1,
                    "only_local": false
                }))
                .await
            {
                Ok(history) => history,
                Err(_) => return ConversationState::Unknown,
            };
            history
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|messages| messages.iter().find(|message| !message.is_null()))
                .cloned()
        };

        let Some(last_message) = last_message else {
            return ConversationState::Empty;
        };
        if last_message
            .get("is_outgoing")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return ConversationState::Active;
        }

        // TDLib doesn't support sender-filtered searches in secret chats. The latest
        // incoming message is still safe to label as awaiting a reply, but we don't
        // infer that the account has never replied.
        if kind == ChatKind::Secret {
            return ConversationState::AwaitingReply;
        }
        let own_user_id = self.own_user_id.load(Ordering::Acquire);
        if own_user_id <= 0 {
            return ConversationState::AwaitingReply;
        }
        let sent_by_user = match self
            .client
            .request(json!({
                "@type": "searchChatMessages",
                "chat_id": chat_id,
                "topic_id": null,
                "query": "",
                "sender_id": { "@type": "messageSenderUser", "user_id": own_user_id },
                "from_message_id": 0,
                "offset": 0,
                "limit": 1,
                "filter": null
            }))
            .await
        {
            Ok(response) => {
                response
                    .get("total_count")
                    .and_then(Value::as_i64)
                    .is_some_and(|count| count > 0)
                    || response
                        .get("messages")
                        .and_then(Value::as_array)
                        .is_some_and(|messages| messages.iter().any(|message| !message.is_null()))
            }
            Err(_) => return ConversationState::AwaitingReply,
        };
        if sent_by_user {
            ConversationState::AwaitingReply
        } else if role == ChatRole::Member || kind == ChatKind::Direct {
            ConversationState::NeverReplied
        } else {
            // Admins can post as the group/channel identity. A zero-result user-sender
            // search can't prove they never replied, so keep it out of the shortlist.
            ConversationState::Unknown
        }
    }

    async fn search_current(
        &self,
        request: &SearchRequest,
        generation: u64,
    ) -> Result<SearchPage<MessageSnapshot>, AppError> {
        let mut completion = SearchCompletion::Complete;
        if request.privacy_scan {
            let items = self
                .privacy_search(request, generation, &mut completion)
                .await?;
            return Ok(SearchPage {
                items,
                next_cursor: None,
                completion,
            });
        }
        let kinds = self.chat_kinds.read().await.clone();
        let mut mapped = Vec::new();
        let mut seen = HashSet::new();
        let mut candidates: Vec<_> = self
            .raw_search(request, generation, &mut completion)
            .await?
            .into_iter()
            .filter(|raw| {
                let chat_id = value_i64(raw.get("chat_id")).unwrap_or_default();
                let message_id = value_i64(raw.get("id")).unwrap_or_default();
                seen.insert((chat_id, message_id)) && raw_message_matches(raw, request, &kinds)
            })
            .collect();
        // TDLib returns normal and secret hits separately. Choose the newest
        // matches across both streams before spending the hydration budget.
        if candidates.len() > request.limit {
            candidates.sort_by_cached_key(|raw| std::cmp::Reverse(value_i64(raw.get("date"))));
            candidates.truncate(request.limit);
            if completion == SearchCompletion::Complete {
                completion = SearchCompletion::ResultLimit;
            }
        }
        let hydration = stream::iter(candidates)
            .map(|raw| async move { self.map_message_for_search(&raw, Some(generation)).await })
            .buffered(MESSAGE_MAPPING_CONCURRENCY);
        tokio::pin!(hydration);
        while let Some(message) = hydration.next().await {
            self.ensure_current_search(generation)?;
            if let Some(message) = message? {
                mapped.push(message);
            }
        }
        self.ensure_current_search(generation)?;
        mapped.sort_by_key(|message| std::cmp::Reverse(message.sent_at));
        Ok(SearchPage {
            items: mapped,
            next_cursor: None,
            completion,
        })
    }

    fn search_is_current(&self, generation: u64) -> bool {
        *self.search_generation.borrow() == generation
    }

    fn ensure_current_search(&self, generation: u64) -> Result<(), AppError> {
        if self.search_is_current(generation) {
            Ok(())
        } else {
            Err(AppError::Gateway("TDLIB_SEARCH_SUPERSEDED".into()))
        }
    }

    async fn raw_search(
        &self,
        request: &SearchRequest,
        generation: u64,
        completion: &mut SearchCompletion,
    ) -> Result<Vec<Value>, AppError> {
        let server_filter = search_filter(&request.content_kinds);
        if !request.chat_ids.is_empty() {
            let kinds = self.chat_kinds.read().await.clone();
            let mut all = Vec::new();
            for (index, chat_id) in request.chat_ids.iter().enumerate() {
                self.ensure_current_search(generation)?;
                let secret = kinds.get(chat_id) == Some(&ChatKind::Secret);
                if secret && !request.query.is_empty() {
                    all.extend(
                        self.search_secret(
                            *chat_id,
                            request,
                            server_filter.clone(),
                            generation,
                            completion,
                        )
                        .await?,
                    );
                } else {
                    all.extend(
                        self.search_chat(
                            *chat_id,
                            request,
                            server_filter.clone(),
                            generation,
                            completion,
                        )
                        .await?,
                    );
                }
                if all.len() >= request.limit.saturating_mul(2) {
                    if index + 1 < request.chat_ids.len()
                        && *completion == SearchCompletion::Complete
                    {
                        *completion = SearchCompletion::CandidateLimit;
                    }
                    break;
                }
            }
            return Ok(all);
        }
        if request.query.is_empty() {
            return Ok(Vec::new());
        }
        let mut all = self
            .search_global(request, server_filter.clone(), generation, completion)
            .await?;
        all.extend(
            self.search_secret(0, request, server_filter, generation, completion)
                .await?,
        );
        Ok(all)
    }

    async fn search_global(
        &self,
        request: &SearchRequest,
        filter: Value,
        generation: u64,
        completion: &mut SearchCompletion,
    ) -> Result<Vec<Value>, AppError> {
        let mut messages = Vec::new();
        let mut offset = String::new();
        let mut seen_offsets = HashSet::new();
        let mut page_count = 0;
        while messages.len() < request.limit.saturating_mul(2).max(100) {
            self.ensure_current_search(generation)?;
            check_search_page_budget(&mut page_count)?;
            let response = self
                .client
                .request(json!({
                    "@type": "searchMessages",
                    "chat_list": null,
                    "query": request.query,
                    "offset": offset,
                    "limit": 100,
                    "filter": filter,
                    "chat_type_filter": null,
                    "min_date": timestamp_i32(request.min_date),
                    "max_date": timestamp_i32(request.max_date)
                }))
                .await;
            self.ensure_current_search(generation)?;
            let response = response?;
            append_raw_messages(&mut messages, &response);
            let next = response
                .get("next_offset")
                .and_then(Value::as_str)
                .unwrap_or("");
            if next.is_empty() {
                return Ok(messages);
            }
            if next == offset || !seen_offsets.insert(next.to_owned()) {
                *completion = SearchCompletion::Incomplete;
                break;
            }
            offset = next.to_owned();
        }
        if messages.len() >= request.limit.saturating_mul(2).max(100)
            && *completion == SearchCompletion::Complete
        {
            *completion = SearchCompletion::CandidateLimit;
        }
        Ok(messages)
    }

    async fn search_secret(
        &self,
        chat_id: i64,
        request: &SearchRequest,
        filter: Value,
        generation: u64,
        completion: &mut SearchCompletion,
    ) -> Result<Vec<Value>, AppError> {
        let mut messages = Vec::new();
        let mut offset = String::new();
        let mut seen_offsets = HashSet::new();
        let mut page_count = 0;
        while messages.len() < request.limit.saturating_mul(2).max(100) {
            self.ensure_current_search(generation)?;
            check_search_page_budget(&mut page_count)?;
            let response = self
                .client
                .request(json!({
                    "@type": "searchSecretMessages",
                    "chat_id": chat_id,
                    "query": request.query,
                    "offset": offset,
                    "limit": 100,
                    "filter": filter
                }))
                .await;
            self.ensure_current_search(generation)?;
            let response = response?;
            append_raw_messages(&mut messages, &response);
            let next = response
                .get("next_offset")
                .and_then(Value::as_str)
                .unwrap_or("");
            if next.is_empty() {
                return Ok(messages);
            }
            if next == offset || !seen_offsets.insert(next.to_owned()) {
                *completion = SearchCompletion::Incomplete;
                break;
            }
            offset = next.to_owned();
        }
        if messages.len() >= request.limit.saturating_mul(2).max(100)
            && *completion == SearchCompletion::Complete
        {
            *completion = SearchCompletion::CandidateLimit;
        }
        Ok(messages)
    }

    async fn search_chat(
        &self,
        chat_id: i64,
        request: &SearchRequest,
        filter: Value,
        generation: u64,
        completion: &mut SearchCompletion,
    ) -> Result<Vec<Value>, AppError> {
        let mut messages = Vec::new();
        let mut from_message_id = 0_i64;
        let mut seen_cursors = HashSet::new();
        let mut page_count = 0;
        while messages.len() < request.limit.saturating_mul(2).max(100) {
            self.ensure_current_search(generation)?;
            check_search_page_budget(&mut page_count)?;
            let response = self
                .client
                .request(json!({
                    "@type": "searchChatMessages",
                    "chat_id": chat_id,
                    "topic_id": null,
                    "query": request.query,
                    "sender_id": null,
                    "from_message_id": from_message_id,
                    "offset": 0,
                    "limit": 100,
                    "filter": filter
                }))
                .await;
            self.ensure_current_search(generation)?;
            let response = response?;
            append_raw_messages(&mut messages, &response);
            let next = value_i64(response.get("next_from_message_id")).unwrap_or(0);
            if next == 0 {
                return Ok(messages);
            }
            if next == from_message_id || !seen_cursors.insert(next) {
                *completion = SearchCompletion::Incomplete;
                break;
            }
            from_message_id = next;
        }
        if messages.len() >= request.limit.saturating_mul(2).max(100)
            && *completion == SearchCompletion::Complete
        {
            *completion = SearchCompletion::CandidateLimit;
        }
        Ok(messages)
    }

    async fn raw_own_messages(&self, chat_id: i64) -> Result<Vec<Value>, AppError> {
        let mut own_user_id = self.own_user_id.load(Ordering::Acquire);
        if own_user_id <= 0 {
            let me = self.client.request(json!({ "@type": "getMe" })).await?;
            own_user_id = required_i64(me.get("id"), "user.id")?;
            self.own_user_id.store(own_user_id, Ordering::Release);
        }

        let mut messages = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut from_message_id = 0_i64;
        let mut page_count = 0;
        while messages.len() < CHAT_CLEANUP_MESSAGE_LIMIT {
            check_search_page_budget(&mut page_count)?;
            let response = self
                .client
                .request(json!({
                    "@type": "searchChatMessages",
                    "chat_id": chat_id,
                    "topic_id": null,
                    "query": "",
                    "sender_id": { "@type": "messageSenderUser", "user_id": own_user_id },
                    "from_message_id": from_message_id,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }))
                .await?;
            for message in response
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|message| !message.is_null())
            {
                let message_id = value_i64(message.get("id")).unwrap_or_default();
                if seen.insert(message_id) {
                    messages.push(message.clone());
                    if messages.len() >= CHAT_CLEANUP_MESSAGE_LIMIT {
                        break;
                    }
                }
            }
            let next = value_i64(response.get("next_from_message_id")).unwrap_or(0);
            if next == 0 || next == from_message_id || !seen_cursors.insert(next) {
                break;
            }
            from_message_id = next;
        }
        Ok(messages)
    }

    async fn raw_chat_messages(&self, chat_id: i64) -> Result<Vec<Value>, AppError> {
        let mut messages = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut from_message_id = 0_i64;
        let mut page_count = 0;
        while messages.len() < CHAT_CLEANUP_MESSAGE_LIMIT {
            check_search_page_budget(&mut page_count)?;
            let response = self
                .client
                .request(json!({
                    "@type": "searchChatMessages",
                    "chat_id": chat_id,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": from_message_id,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }))
                .await?;
            for message in response
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|message| !message.is_null())
            {
                let message_id = value_i64(message.get("id")).unwrap_or_default();
                if seen.insert(message_id) {
                    messages.push(message.clone());
                    if messages.len() >= CHAT_CLEANUP_MESSAGE_LIMIT {
                        break;
                    }
                }
            }
            let next = value_i64(response.get("next_from_message_id")).unwrap_or(0);
            if next == 0 || next == from_message_id || !seen_cursors.insert(next) {
                break;
            }
            from_message_id = next;
        }
        Ok(messages)
    }

    async fn map_message(&self, message: &Value) -> Result<MessageSnapshot, AppError> {
        self.map_message_for_search(message, None)
            .await?
            .ok_or(AppError::StateUnavailable)
    }

    async fn map_message_for_search(
        &self,
        message: &Value,
        generation: Option<u64>,
    ) -> Result<Option<MessageSnapshot>, AppError> {
        if generation.is_some_and(|generation| !self.search_is_current(generation)) {
            return Ok(None);
        }
        let chat_id = required_i64(message.get("chat_id"), "message.chat_id")?;
        let message_id = required_i64(message.get("id"), "message.id")?;
        let is_outgoing = message
            .get("is_outgoing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (sender_id, sender_is_chat) = message
            .get("sender_id")
            .map(message_sender_id)
            .unwrap_or((0, false));
        let sender_name = if is_outgoing {
            "You".into()
        } else {
            self.sender_name(sender_id, sender_is_chat).await
        };
        if generation.is_some_and(|generation| !self.search_is_current(generation)) {
            return Ok(None);
        }
        let content = message.get("content").unwrap_or(&Value::Null);
        let (content_kind, preview) = content_preview(content);
        let properties = self
            .client
            .request(json!({
                "@type": "getMessageProperties",
                "chat_id": chat_id,
                "message_id": message_id
            }))
            .await
            .ok();
        if generation.is_some_and(|generation| !self.search_is_current(generation)) {
            return Ok(None);
        }
        let deletion_reach = properties
            .as_ref()
            .map_or(DeletionReach::None, |properties| {
                if properties
                    .get("can_be_deleted_for_all_users")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    DeletionReach::Everyone
                } else if properties
                    .get("can_be_deleted_only_for_self")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    DeletionReach::SelfOnly
                } else {
                    DeletionReach::None
                }
            });
        let date = value_i64(message.get("date")).unwrap_or_default();
        let sent_at = DateTime::from_timestamp(date, 0).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
        Ok(Some(MessageSnapshot {
            chat_id,
            message_id,
            sender_id,
            sender_name,
            sent_at,
            is_outgoing,
            content_kind,
            preview,
            privacy_findings: Vec::new(),
            album_id: value_i64(message.get("media_album_id")).filter(|id| *id != 0),
            is_pinned: message
                .get("is_pinned")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            deletion_reach,
        }))
    }

    async fn sender_name(&self, id: i64, is_chat: bool) -> String {
        if id == 0 {
            return "Unknown sender".into();
        }
        if let Some(name) = self.sender_names.read().await.get(&(is_chat, id)).cloned() {
            return name;
        }
        let response = if is_chat {
            self.request_chat(id).await
        } else {
            self.client
                .request(json!({ "@type": "getUser", "user_id": id }))
                .await
        };
        let name = match response {
            Ok(value) if is_chat => value
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Unknown chat")
                .to_owned(),
            Ok(value) => {
                let name = display_user_name(&value);
                if name.is_empty() {
                    "Unknown sender".into()
                } else {
                    name
                }
            }
            Err(_) => "Unknown sender".into(),
        };
        self.sender_names
            .write()
            .await
            .insert((is_chat, id), name.clone());
        name
    }

    async fn privacy_search(
        &self,
        request: &SearchRequest,
        generation: u64,
        completion: &mut SearchCompletion,
    ) -> Result<Vec<MessageSnapshot>, AppError> {
        let kinds = self.chat_kinds.read().await.clone();
        let mut chat_ids = if request.chat_ids.is_empty() {
            kinds.keys().copied().collect::<Vec<_>>()
        } else {
            request.chat_ids.clone()
        };
        chat_ids.sort_unstable();
        chat_ids.dedup();
        let query_tokens: Vec<_> = request
            .query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let server_filter = search_filter(&request.content_kinds);
        let mut matches = Vec::new();
        let mut matched_message_ids = HashSet::new();

        for chat_id in chat_ids {
            self.ensure_current_search(generation)?;
            if !request.chat_kinds.is_empty()
                && !kinds
                    .get(&chat_id)
                    .is_some_and(|kind| request.chat_kinds.contains(kind))
            {
                continue;
            }
            let mut from_message_id = 0_i64;
            let mut seen_cursors = HashSet::new();
            let mut page_count = 0_usize;
            loop {
                self.ensure_current_search(generation)?;
                check_search_page_budget(&mut page_count)?;
                let response = self
                    .client
                    .request(json!({
                        "@type": "searchChatMessages",
                        "chat_id": chat_id,
                        "topic_id": null,
                        "query": "",
                        "sender_id": null,
                        "from_message_id": from_message_id,
                        "offset": 0,
                        "limit": 100,
                        "filter": server_filter
                    }))
                    .await;
                self.ensure_current_search(generation)?;
                let response = match response {
                    Ok(response) => response,
                    Err(AppError::Gateway(message)) if message.starts_with("404 ") => {
                        *completion = SearchCompletion::Incomplete;
                        break;
                    }
                    Err(error) => return Err(error),
                };
                let raw_messages = response
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut candidates = Vec::new();
                let mut candidate_ids = HashSet::new();
                for raw in &raw_messages {
                    self.ensure_current_search(generation)?;
                    let message_id = value_i64(raw.get("id")).unwrap_or_default();
                    if message_id == 0 || (from_message_id != 0 && message_id == from_message_id) {
                        continue;
                    }
                    if matched_message_ids.contains(&(chat_id, message_id))
                        || !candidate_ids.insert(message_id)
                        || !raw_message_matches(raw, request, &kinds)
                    {
                        continue;
                    }
                    let content = raw.get("content").unwrap_or(&Value::Null);
                    let (content_kind, _) = content_preview(content);
                    let full_text = sensitive_content_text(content);
                    let findings = detect_sensitive_data(&full_text, content_kind);
                    if findings.is_empty() {
                        continue;
                    }
                    candidates.push((raw.clone(), findings, full_text));
                }
                let hydration = stream::iter(candidates)
                    .map(|(raw, findings, full_text)| {
                        let query_tokens = &query_tokens;
                        async move {
                            let Some(mut message) =
                                self.map_message_for_search(&raw, Some(generation)).await?
                            else {
                                return Ok::<_, AppError>(None);
                            };
                            let searchable =
                                format!("{full_text} {}", message.sender_name).to_lowercase();
                            if !query_tokens.iter().all(|token| searchable.contains(token)) {
                                return Ok(None);
                            }
                            message.privacy_findings = findings;
                            Ok(Some(message))
                        }
                    })
                    .buffered(MESSAGE_MAPPING_CONCURRENCY);
                tokio::pin!(hydration);
                while let Some(message) = hydration.next().await {
                    self.ensure_current_search(generation)?;
                    let Some(message) = message? else { continue };
                    matched_message_ids.insert((chat_id, message.message_id));
                    matches.push(message);
                    // Remember overflow before either trim can hide it. Keep scanning
                    // for newer matches and let incomplete history take precedence.
                    if matches.len() > request.limit && *completion == SearchCompletion::Complete {
                        *completion = SearchCompletion::ResultLimit;
                    }
                    if matches.len() > request.limit.saturating_mul(2) {
                        matches.sort_by_key(|message| std::cmp::Reverse(message.sent_at));
                        matches.truncate(request.limit);
                        matched_message_ids.retain(|(chat_id, message_id)| {
                            matches.iter().any(|message| {
                                message.chat_id == *chat_id && message.message_id == *message_id
                            })
                        });
                    }
                }
                let next = value_i64(response.get("next_from_message_id")).unwrap_or(0);
                if next == 0 {
                    break;
                }
                if next == from_message_id || !seen_cursors.insert(next) {
                    *completion = SearchCompletion::Incomplete;
                    break;
                }
                if !raw_messages.is_empty()
                    && request.min_date.is_some_and(|minimum| {
                        raw_messages.iter().all(|message| {
                            value_i64(message.get("date"))
                                .and_then(|date| DateTime::from_timestamp(date, 0))
                                .is_some_and(|date| date < minimum)
                        })
                    })
                {
                    break;
                }
                from_message_id = next;
            }
        }
        self.ensure_current_search(generation)?;
        matches.sort_by_key(|message| std::cmp::Reverse(message.sent_at));
        matches.truncate(request.limit);
        Ok(matches)
    }

    async fn submit_auth_request(&self, stage: AuthStage, request: Value) -> Result<(), AppError> {
        let current = self.auth();
        if current.stage != stage {
            return Err(AppError::InvalidRequest(
                "the authentication step changed; refresh and try again".into(),
            ));
        }
        self.client.request(request).await.map(|_| ())
    }
}

impl TelegramSession for LiveGateway {
    fn info(&self) -> GatewayInfo {
        GatewayInfo {
            mode: "live",
            account_label: self
                .account_label
                .read()
                .map(|value| value.clone())
                .unwrap_or_else(|_| "Telegram account".into()),
            reason: None,
        }
    }

    fn auth(&self) -> AuthSnapshot {
        self.auth
            .read()
            .map(|value| value.clone())
            .unwrap_or(AuthSnapshot {
                stage: AuthStage::Error,
                hint: Some("Authentication state is unavailable.".into()),
                qr_link: None,
            })
    }

    fn verified_identity(&self) -> Option<VerifiedTelegramIdentity> {
        self.identity
            .lock()
            .ok()
            .and_then(|identity| identity.verified.clone())
    }

    fn catalog_progress(&self) -> CatalogProgress {
        self.catalog_progress_snapshot()
    }
}

#[async_trait]
impl TelegramRead for LiveGateway {
    async fn chats(&self) -> Result<Vec<ChatSummary>, AppError> {
        if !self.is_ready() {
            return Ok(Vec::new());
        }
        self.chat_summaries().await
    }

    async fn chat_by_id(&self, chat_id: i64) -> Result<Option<ChatSummary>, AppError> {
        self.ensure_ready()?;
        let chat = match self.request_chat(chat_id).await {
            Ok(chat) => chat,
            Err(AppError::Gateway(message)) if message.starts_with("404 ") => {
                self.apply_chat_summary_updates(vec![(chat_id, None)]).await;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        if !chat_is_in_catalog(&chat) {
            self.apply_chat_summary_updates(vec![(chat_id, None)]).await;
            return Ok(None);
        }
        let summary = self.map_chat(&chat).await?;
        self.apply_chat_summary_updates(vec![(chat_id, Some(summary.clone()))])
            .await;
        self.dirty_chat_summaries.lock().await.remove(&chat_id);
        Ok(Some(summary))
    }

    async fn search(&self, request: &SearchRequest) -> Result<Vec<MessageSnapshot>, AppError> {
        Ok(self.search_result(request).await?.items)
    }

    async fn search_result(
        &self,
        request: &SearchRequest,
    ) -> Result<SearchPage<MessageSnapshot>, AppError> {
        self.ensure_ready()?;
        let mut changes = self.search_generation.subscribe();
        let mut generation = 0;
        self.search_generation.send_modify(|current| {
            *current = current.wrapping_add(1);
            generation = *current;
        });
        if *changes.borrow_and_update() != generation {
            return Err(AppError::Gateway("TDLIB_SEARCH_SUPERSEDED".into()));
        }
        let changed = changes.changed();
        let search = self.search_current(request, generation);
        futures_util::pin_mut!(changed, search);
        match futures_util::future::select(changed, search).await {
            futures_util::future::Either::Left(_) => {
                Err(AppError::Gateway("TDLIB_SEARCH_SUPERSEDED".into()))
            }
            futures_util::future::Either::Right((result, _)) => {
                self.ensure_current_search(generation)?;
                result
            }
        }
    }

    async fn own_messages(&self, chat_id: i64) -> Result<Vec<MessageSnapshot>, AppError> {
        self.ensure_ready()?;
        stream::iter(self.raw_own_messages(chat_id).await?)
            .map(|raw| async move { self.map_message(&raw).await })
            .buffer_unordered(MESSAGE_MAPPING_CONCURRENCY)
            .try_collect()
            .await
    }

    async fn chat_messages(&self, chat_id: i64) -> Result<Vec<MessageSnapshot>, AppError> {
        self.ensure_ready()?;
        stream::iter(self.raw_chat_messages(chat_id).await?)
            .map(|raw| async move { self.map_message(&raw).await })
            .buffer_unordered(MESSAGE_MAPPING_CONCURRENCY)
            .try_collect()
            .await
    }

    async fn messages_by_ids(&self, ids: &[(i64, i64)]) -> Result<Vec<MessageSnapshot>, AppError> {
        self.ensure_ready()?;
        let mut requested = HashSet::with_capacity(ids.len());
        let mut by_chat: HashMap<i64, Vec<i64>> = HashMap::new();
        for (chat_id, message_id) in ids {
            if !requested.insert((*chat_id, *message_id)) {
                return Err(tdlib_response_mismatch("duplicate requested message"));
            }
            by_chat.entry(*chat_id).or_default().push(*message_id)
        }
        let mut raw_by_id = HashMap::with_capacity(ids.len());
        for (chat_id, message_ids) in by_chat {
            for chunk in message_ids.chunks(100) {
                let response = self
                    .client
                    .request(json!({
                        "@type": "getMessages",
                        "chat_id": chat_id,
                        "message_ids": chunk
                    }))
                    .await?;
                let messages = response
                    .get("messages")
                    .and_then(Value::as_array)
                    .ok_or_else(|| tdlib_response_mismatch("getMessages.messages missing"))?;
                if messages.len() != chunk.len() {
                    return Err(tdlib_response_mismatch("getMessages result count"));
                }
                let expected = chunk.iter().copied().collect::<HashSet<_>>();
                let mut seen = HashSet::with_capacity(chunk.len());
                for message in messages {
                    if message.is_null() {
                        return Err(tdlib_response_mismatch("getMessages null result"));
                    }
                    let response_chat_id = required_i64(message.get("chat_id"), "message.chat_id")?;
                    let response_message_id = required_i64(message.get("id"), "message.id")?;
                    if response_chat_id != chat_id || !expected.contains(&response_message_id) {
                        return Err(tdlib_response_mismatch("getMessages foreign result"));
                    }
                    if !seen.insert(response_message_id) {
                        return Err(tdlib_response_mismatch("getMessages duplicate result"));
                    }
                    raw_by_id.insert((response_chat_id, response_message_id), message.clone());
                }
                if seen.len() != expected.len() {
                    return Err(tdlib_response_mismatch("getMessages missing result"));
                }
            }
        }

        let mut snapshots = Vec::with_capacity(ids.len());
        for id in ids {
            let raw = raw_by_id
                .remove(id)
                .ok_or_else(|| tdlib_response_mismatch("getMessages missing requested result"))?;
            snapshots.push(self.map_message(&raw).await?);
        }
        Ok(snapshots)
    }

    async fn sender_name(&self, sender_id: i64) -> Result<String, AppError> {
        self.ensure_ready()?;
        Ok(self.sender_name(sender_id, sender_id < 0).await)
    }

    async fn current_reach(
        &self,
        chat_id: i64,
        message_id: i64,
    ) -> Result<Option<DeletionReach>, AppError> {
        self.ensure_ready()?;
        let response = match self
            .client
            .request(json!({
                "@type": "getMessageProperties", "chat_id": chat_id, "message_id": message_id
            }))
            .await
        {
            Ok(response) => response,
            Err(AppError::Gateway(message)) if message.starts_with("404 ") => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(
            if response
                .get("can_be_deleted_for_all_users")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                DeletionReach::Everyone
            } else if response
                .get("can_be_deleted_only_for_self")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                DeletionReach::SelfOnly
            } else {
                DeletionReach::None
            },
        ))
    }
}

#[async_trait]
impl TelegramMutation for LiveGateway {
    async fn delete_messages_for_everyone(
        &self,
        chat_id: i64,
        message_ids: &[i64],
    ) -> Result<(), AppError> {
        self.ensure_ready()?;
        if message_ids.is_empty() || message_ids.len() > 100 {
            return Err(AppError::InvalidRequest(
                "TDLib deletion batches must contain 1–100 messages".into(),
            ));
        }
        self.client.request(json!({
            "@type": "deleteMessages", "chat_id": chat_id, "message_ids": message_ids, "revoke": true
        })).await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }

    async fn clear_history_for_everyone(&self, chat_id: i64) -> Result<(), AppError> {
        self.ensure_ready()?;
        self.client
            .request(json!({
                "@type": "deleteChatHistory", "chat_id": chat_id,
                "remove_from_chat_list": true, "revoke": true
            }))
            .await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }

    async fn clear_history_for_everyone_keep_chat(&self, chat_id: i64) -> Result<(), AppError> {
        self.ensure_ready()?;
        self.client
            .request(json!({
                "@type": "deleteChatHistory", "chat_id": chat_id,
                "remove_from_chat_list": false, "revoke": true
            }))
            .await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }

    async fn remove_chat_for_self(&self, chat_id: i64) -> Result<(), AppError> {
        self.ensure_ready()?;
        self.client
            .request(json!({
                "@type": "deleteChatHistory", "chat_id": chat_id,
                "remove_from_chat_list": true, "revoke": false
            }))
            .await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }

    async fn delete_group(&self, chat_id: i64) -> Result<(), AppError> {
        self.ensure_ready()?;
        self.client
            .request(json!({ "@type": "deleteChat", "chat_id": chat_id }))
            .await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }

    async fn leave_chat(&self, chat_id: i64) -> Result<(), AppError> {
        self.ensure_ready()?;
        self.client
            .request(json!({ "@type": "leaveChat", "chat_id": chat_id }))
            .await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }

    async fn delete_messages_by_sender(
        &self,
        chat_id: i64,
        sender_id: i64,
    ) -> Result<(), AppError> {
        self.ensure_ready()?;
        let sender = if sender_id > 0 {
            json!({ "@type": "messageSenderUser", "user_id": sender_id })
        } else {
            json!({ "@type": "messageSenderChat", "chat_id": sender_id })
        };
        self.client
            .request(json!({
                "@type": "deleteChatMessagesBySender", "chat_id": chat_id, "sender_id": sender
            }))
            .await?;
        self.mark_chat_summary_dirty(chat_id).await;
        Ok(())
    }
}

#[async_trait]
impl TelegramConnectionIo for LiveGateway {
    async fn request_qr_auth(&self) -> Result<(), AppError> {
        if !matches!(
            self.auth().stage,
            AuthStage::WaitingForPhone
                | AuthStage::WaitingForCode
                | AuthStage::WaitingForPassword
                | AuthStage::WaitingForEmailAddress
                | AuthStage::WaitingForEmailCode
        ) {
            return Err(AppError::InvalidRequest(
                "QR sign-in is not available at this authentication step".into(),
            ));
        }
        self.client
            .request(json!({ "@type": "requestQrCodeAuthentication", "other_user_ids": [] }))
            .await
            .map(|_| ())
    }

    async fn submit_phone(&self, phone: &str) -> Result<(), AppError> {
        let phone = bounded_secret(phone, 3, 32, "phone number")?;
        self.submit_auth_request(
            AuthStage::WaitingForPhone,
            json!({
                "@type": "setAuthenticationPhoneNumber", "phone_number": phone, "settings": null
            }),
        )
        .await
    }

    async fn submit_email_address(&self, email: &str) -> Result<(), AppError> {
        let email = bounded_secret(email, 3, 254, "email address")?;
        self.submit_auth_request(
            AuthStage::WaitingForEmailAddress,
            json!({
                "@type": "setAuthenticationEmailAddress", "email_address": email
            }),
        )
        .await
    }

    async fn submit_email_code(&self, code: &str) -> Result<(), AppError> {
        let code = bounded_secret(code, 1, 32, "email code")?;
        self.submit_auth_request(
            AuthStage::WaitingForEmailCode,
            json!({
                "@type": "checkAuthenticationEmailCode",
                "code": { "@type": "emailAddressAuthenticationCode", "code": code }
            }),
        )
        .await
    }

    async fn submit_code(&self, code: &str) -> Result<(), AppError> {
        let code = bounded_secret(code, 1, 32, "authentication code")?;
        self.submit_auth_request(
            AuthStage::WaitingForCode,
            json!({
                "@type": "checkAuthenticationCode", "code": code
            }),
        )
        .await
    }

    async fn submit_password(&self, password: &str) -> Result<(), AppError> {
        if password.is_empty() || password.chars().count() > 256 {
            return Err(AppError::InvalidRequest(
                "password length is invalid".into(),
            ));
        }
        self.submit_auth_request(
            AuthStage::WaitingForPassword,
            json!({
                "@type": "checkAuthenticationPassword", "password": password
            }),
        )
        .await
    }

    async fn close(&self) -> Result<(), AppError> {
        if matches!(self.auth().stage, AuthStage::Closed | AuthStage::LoggingOut) {
            return Ok(());
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.client.request(json!({ "@type": "close" })),
        )
        .await
        .map_err(|_| AppError::Gateway("TDLIB_CLOSE_TIMEOUT".into()))??;
        Ok(())
    }
}

fn check_search_page_budget(page_count: &mut usize) -> Result<(), AppError> {
    *page_count = page_count.saturating_add(1);
    if *page_count > TDLIB_SEARCH_MAX_PAGES {
        return Err(AppError::Gateway("TDLIB_SEARCH_PAGE_LIMIT".into()));
    }
    Ok(())
}

fn raw_message_matches(
    message: &Value,
    request: &SearchRequest,
    kinds: &HashMap<i64, ChatKind>,
) -> bool {
    let chat_id = value_i64(message.get("chat_id")).unwrap_or_default();
    if !request.chat_kinds.is_empty()
        && !kinds
            .get(&chat_id)
            .is_some_and(|kind| request.chat_kinds.contains(kind))
    {
        return false;
    }
    let is_outgoing = message
        .get("is_outgoing")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if matches!(request.direction, MessageDirection::Mine) && !is_outgoing
        || matches!(request.direction, MessageDirection::Others) && is_outgoing
        || request.exclude_pinned
            && message
                .get("is_pinned")
                .and_then(Value::as_bool)
                .unwrap_or(false)
    {
        return false;
    }
    let date = value_i64(message.get("date")).unwrap_or_default();
    let sent_at = DateTime::from_timestamp(date, 0).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    if request.min_date.is_some_and(|minimum| sent_at < minimum)
        || request.max_date.is_some_and(|maximum| sent_at > maximum)
    {
        return false;
    }
    request.content_kinds.is_empty()
        || request
            .content_kinds
            .contains(&content_preview(message.get("content").unwrap_or(&Value::Null)).0)
}

fn append_raw_messages(destination: &mut Vec<Value>, response: &Value) {
    if let Some(messages) = response.get("messages").and_then(Value::as_array) {
        destination.extend(
            messages
                .iter()
                .filter(|message| !message.is_null())
                .cloned(),
        );
    }
}

fn value_i64(value: Option<&Value>) -> Option<i64> {
    value.and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn chat_is_in_catalog(chat: &Value) -> bool {
    chat.get("positions")
        .and_then(Value::as_array)
        .is_some_and(|positions| {
            positions.iter().any(|position| {
                matches!(
                    position.pointer("/list/@type").and_then(Value::as_str),
                    Some("chatListMain" | "chatListArchive")
                ) && value_i64(position.get("order")).unwrap_or_default() != 0
            })
        })
}

fn required_i64(value: Option<&Value>, field: &str) -> Result<i64, AppError> {
    value_i64(value).ok_or_else(|| AppError::Gateway(format!("TDLIB_FIELD_MISSING: {field}")))
}

fn require_matching_response_id(
    response: &Value,
    expected_id: i64,
    field: &str,
) -> Result<(), AppError> {
    let actual_id = required_i64(response.get("id"), field)?;
    if actual_id != expected_id {
        return Err(tdlib_response_mismatch(field));
    }
    Ok(())
}

fn tdlib_response_mismatch(context: &str) -> AppError {
    AppError::Gateway(format!("TDLIB_RESPONSE_MISMATCH: {context}"))
}

fn value_u32(value: Option<&Value>) -> Option<u32> {
    value_i64(value).and_then(|value| value.try_into().ok())
}

fn message_sender_id(sender: &Value) -> (i64, bool) {
    match sender.get("@type").and_then(Value::as_str) {
        Some("messageSenderChat") => (value_i64(sender.get("chat_id")).unwrap_or_default(), true),
        _ => (value_i64(sender.get("user_id")).unwrap_or_default(), false),
    }
}

fn role_from_status(status: Option<&Value>) -> (ChatRole, bool, bool) {
    let Some(status) = status else {
        return (ChatRole::Member, false, false);
    };
    match status.get("@type").and_then(Value::as_str) {
        Some("chatMemberStatusCreator") => (ChatRole::Owner, true, false),
        Some("chatMemberStatusAdministrator") => {
            let can_delete = status
                .pointer("/rights/can_delete_messages")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (
                if can_delete {
                    ChatRole::AdminWithDelete
                } else {
                    ChatRole::AdminLimited
                },
                can_delete,
                true,
            )
        }
        Some("chatMemberStatusMember") => (ChatRole::Member, false, true),
        Some("chatMemberStatusRestricted") => (
            ChatRole::Member,
            false,
            status
                .get("is_member")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        _ => (ChatRole::Member, false, false),
    }
}

fn search_filter(kinds: &[ContentKind]) -> Value {
    if kinds.len() != 1 {
        return Value::Null;
    }
    let filter = match kinds[0] {
        ContentKind::Photo => "searchMessagesFilterPhoto",
        ContentKind::Video => "searchMessagesFilterVideo",
        ContentKind::File => "searchMessagesFilterDocument",
        ContentKind::Voice => "searchMessagesFilterVoiceNote",
        ContentKind::Audio => "searchMessagesFilterAudio",
        ContentKind::Animation => "searchMessagesFilterAnimation",
        _ => return Value::Null,
    };
    json!({ "@type": filter })
}

fn timestamp_i32(value: Option<DateTime<Utc>>) -> i32 {
    value.map_or(0, |value| {
        value.timestamp().clamp(0, i32::MAX as i64) as i32
    })
}

fn display_user_name(user: &Value) -> String {
    let first = user.get("first_name").and_then(Value::as_str).unwrap_or("");
    let last = user.get("last_name").and_then(Value::as_str).unwrap_or("");
    format!("{first} {last}").trim().to_owned()
}

fn bounded_secret<'a>(
    value: &'a str,
    minimum: usize,
    maximum: usize,
    label: &str,
) -> Result<&'a str, AppError> {
    let value = value.trim();
    let count = value.chars().count();
    if count < minimum || count > maximum {
        return Err(AppError::InvalidRequest(format!(
            "{label} length is invalid"
        )));
    }
    Ok(value)
}

fn content_preview(content: &Value) -> (ContentKind, String) {
    let kind = content
        .get("@type")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let caption = formatted_text(content.get("caption"));
    let (content_kind, fallback) = match kind {
        "messageText" => (ContentKind::Text, formatted_text(content.get("text"))),
        "messagePhoto" => (ContentKind::Photo, "Photo".into()),
        "messageVideo" | "messageVideoNote" => (ContentKind::Video, "Video".into()),
        "messageDocument" => (
            ContentKind::File,
            content
                .pointer("/document/file_name")
                .and_then(Value::as_str)
                .unwrap_or("File")
                .to_owned(),
        ),
        "messageVoiceNote" => (ContentKind::Voice, "Voice message".into()),
        "messageAudio" => (
            ContentKind::Audio,
            content
                .pointer("/audio/title")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("Audio")
                .to_owned(),
        ),
        "messageAnimation" => (ContentKind::Animation, "Animation".into()),
        "messageSticker" => (
            ContentKind::Sticker,
            content
                .pointer("/sticker/emoji")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("Sticker")
                .to_owned(),
        ),
        "messagePoll" => (
            ContentKind::Poll,
            formatted_text(content.pointer("/poll/question")),
        ),
        "messageLocation" | "messageVenue" => (ContentKind::Location, "Location".into()),
        "messageContact" => {
            let first = content
                .pointer("/contact/first_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let last = content
                .pointer("/contact/last_name")
                .and_then(Value::as_str)
                .unwrap_or("");
            (
                ContentKind::Contact,
                format!("Contact · {first} {last}").trim().to_owned(),
            )
        }
        value if value.starts_with("message") => {
            (ContentKind::Service, humanize_message_type(value))
        }
        _ => (ContentKind::Other, "Unsupported message".into()),
    };
    let preview = if caption.is_empty() {
        fallback
    } else {
        caption
    };
    (content_kind, preview.chars().take(300).collect())
}

fn sensitive_content_text(content: &Value) -> String {
    let mut parts = Vec::new();
    for path in ["/text/text", "/caption/text", "/poll/question/text"] {
        if let Some(value) = content.pointer(path).and_then(Value::as_str)
            && !value.is_empty()
        {
            parts.push(value.to_owned());
        }
    }
    for path in [
        "/document/file_name",
        "/audio/file_name",
        "/audio/title",
        "/audio/performer",
        "/contact/first_name",
        "/contact/last_name",
        "/contact/phone_number",
        "/venue/title",
        "/venue/address",
    ] {
        if let Some(value) = content.pointer(path).and_then(Value::as_str)
            && !value.is_empty()
        {
            parts.push(value.to_owned());
        }
    }
    let location = content
        .get("location")
        .or_else(|| content.pointer("/venue/location"));
    if let Some(location) = location
        && let (Some(latitude), Some(longitude)) = (
            location.get("latitude").and_then(Value::as_f64),
            location.get("longitude").and_then(Value::as_f64),
        )
    {
        parts.push(format!("{latitude}, {longitude}"));
    }
    if parts.is_empty() {
        parts.push(content_preview(content).1);
    }
    parts.join(" ")
}

fn formatted_text(value: Option<&Value>) -> String {
    value
        .and_then(|value| value.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn humanize_message_type(value: &str) -> String {
    let value = value.strip_prefix("message").unwrap_or(value);
    let mut output = String::new();
    for character in value.chars() {
        if character.is_uppercase() && !output.is_empty() {
            output.push(' ')
        }
        output.push(character);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{FoundationStore, StoreBinding};
    use crate::providers::telegram::native::tdjson::ScriptedTdJson;
    use crate::providers::telegram::{
        identity::VerifiedTelegramIdentity,
        locators::{TelegramEnvironment, TelegramPayloadValidator, telegram_provider_key},
    };

    const SCRIPTED_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

    fn orchestration_fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../../../tests/fixtures/tdlib/live-orchestration.json"
        ))
        .expect("valid synthetic live TDLib orchestration fixture")
    }

    fn scripted_gateway() -> (Arc<LiveGateway>, ScriptedTdJson, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let (client, script) = TdJsonClient::scripted();
        let gateway = LiveGateway::connect_scripted(
            LiveGatewayConfig::new(
                7,
                Zeroizing::new("synthetic-api-value".into()),
                true,
                directory.path().join("synthetic-profile"),
                [0x31; 32],
            ),
            client,
            Some(
                VerifiedTelegramIdentity::new(
                    TelegramEnvironment::Test,
                    42,
                    Uuid::from_u128(0x700),
                )
                .unwrap(),
            ),
            None,
            false,
        );
        (gateway, script, directory)
    }

    fn unverified_scripted_gateway(
        store: Option<Arc<FoundationStore>>,
        query_initial_authorization: bool,
    ) -> (Arc<LiveGateway>, ScriptedTdJson, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let (client, script) = TdJsonClient::scripted();
        let gateway = LiveGateway::connect_scripted(
            LiveGatewayConfig::new(
                7,
                Zeroizing::new("synthetic-api-value".into()),
                true,
                directory.path().join("synthetic-profile"),
                [0x31; 32],
            ),
            client,
            None,
            store,
            query_initial_authorization,
        );
        (gateway, script, directory)
    }

    async fn wait_for_request_count(script: &ScriptedTdJson, kind: &str, expected: usize) {
        tokio::time::timeout(SCRIPTED_WAIT, async {
            loop {
                let count = script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == kind)
                    .count();
                if count >= expected {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("expected {expected} {kind} requests"));
    }

    async fn wait_for_verified_identity(gateway: &LiveGateway) -> VerifiedTelegramIdentity {
        tokio::time::timeout(SCRIPTED_WAIT, async {
            loop {
                if let Some(identity) = gateway.verified_identity() {
                    break identity;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("verified Telegram identity")
    }

    async fn wait_for_identity_attempt(
        completed: &mut tokio::sync::broadcast::Receiver<Uuid>,
    ) -> Uuid {
        tokio::time::timeout(SCRIPTED_WAIT, completed.recv())
            .await
            .expect("identity callback did not complete")
            .expect("identity callback completion channel")
    }

    fn respond_with_chat_mapping(script: &ScriptedTdJson, case: &Value) {
        let chat_id = value_i64(case.pointer("/chat/id")).unwrap();
        script.respond(
            json!({ "@type": "getChat", "chat_id": chat_id }),
            case["chat"].clone(),
        );
        if !case["detailRequest"].is_null() {
            script.respond(
                case["detailRequest"].clone(),
                case["detailResponse"].clone(),
            );
        }
    }

    fn respond_with_reach(
        script: &ScriptedTdJson,
        chat_id: i64,
        message_id: i64,
        reach: DeletionReach,
    ) {
        script.respond(
            json!({
                "@type": "getMessageProperties",
                "chat_id": chat_id,
                "message_id": message_id
            }),
            json!({
                "@type": "messageProperties",
                "can_be_deleted_for_all_users": reach == DeletionReach::Everyone,
                "can_be_deleted_only_for_self": reach == DeletionReach::SelfOnly
            }),
        );
    }

    fn raw_text_message(
        chat_id: i64,
        message_id: i64,
        date: i64,
        outgoing: bool,
        pinned: bool,
        sender_id: i64,
        text: &str,
    ) -> Value {
        json!({
            "@type": "message",
            "id": message_id,
            "chat_id": chat_id,
            "date": date,
            "is_outgoing": outgoing,
            "is_pinned": pinned,
            "media_album_id": "0",
            "sender_id": { "@type": "messageSenderUser", "user_id": sender_id },
            "content": {
                "@type": "messageText",
                "text": { "@type": "formattedText", "text": text, "entities": [] }
            }
        })
    }

    fn visible_chat(chat_id: i64, title: &str, chat_type: Value, last_message: Value) -> Value {
        json!({
            "@type": "chat",
            "id": chat_id,
            "title": title,
            "positions": [{
                "list": { "@type": "chatListMain" },
                "order": "100"
            }],
            "type": chat_type,
            "can_be_deleted_for_all_users": false,
            "can_be_deleted_only_for_self": true,
            "last_message": last_message
        })
    }

    fn own_sender_search_request(chat_id: i64) -> Value {
        json!({
            "@type": "searchChatMessages",
            "chat_id": chat_id,
            "topic_id": null,
            "query": "",
            "sender_id": { "@type": "messageSenderUser", "user_id": 42 },
            "from_message_id": 0,
            "offset": 0,
            "limit": 1,
            "filter": null
        })
    }

    async fn map_conversation_case(
        gateway: &LiveGateway,
        script: &ScriptedTdJson,
        chat: Value,
        detail: Option<(Value, Value)>,
        history: Option<Value>,
        own_messages: Option<Value>,
    ) -> ConversationState {
        let chat_id = value_i64(chat.get("id")).unwrap();
        script.respond(json!({ "@type": "getChat", "chat_id": chat_id }), chat);
        if let Some((request, response)) = detail {
            script.respond(request, response);
        }
        if let Some(response) = history {
            script.respond(
                json!({
                    "@type": "getChatHistory",
                    "chat_id": chat_id,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 1,
                    "only_local": false
                }),
                response,
            );
        }
        if let Some(response) = own_messages {
            script.respond(own_sender_search_request(chat_id), response);
        }
        gateway
            .chat_by_id(chat_id)
            .await
            .unwrap()
            .expect("synthetic chat is visible")
            .conversation_state
    }

    fn search_request(query: &str) -> SearchRequest {
        SearchRequest {
            query: query.into(),
            chat_ids: Vec::new(),
            chat_kinds: Vec::new(),
            content_kinds: Vec::new(),
            direction: MessageDirection::Any,
            min_date: None,
            max_date: None,
            exclude_pinned: false,
            privacy_scan: false,
            limit: 20,
        }
    }

    async fn wait_for_auth_stage(gateway: &LiveGateway, expected: AuthStage) -> AuthSnapshot {
        tokio::time::timeout(SCRIPTED_WAIT, async {
            loop {
                let snapshot = gateway.auth();
                if snapshot.stage == expected {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("scripted auth did not reach {expected:?}"))
    }

    async fn wait_for_auth_snapshot(
        gateway: &LiveGateway,
        expected_stage: AuthStage,
        expected_hint: &str,
    ) -> AuthSnapshot {
        tokio::time::timeout(SCRIPTED_WAIT, async {
            loop {
                let snapshot = gateway.auth();
                if snapshot.stage == expected_stage
                    && snapshot.hint.as_deref() == Some(expected_hint)
                {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("scripted auth did not reach {expected_stage:?} with {expected_hint:?}")
        })
    }

    async fn wait_for_dirty_chat(gateway: &LiveGateway, chat_id: i64) {
        tokio::time::timeout(SCRIPTED_WAIT, async {
            loop {
                if gateway.dirty_chat_summaries.lock().await.contains(&chat_id) {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("chat {chat_id} was not marked dirty"));
    }

    #[test]
    fn scripted_tdjson_drives_all_production_chat_mapping_branches() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            let fixture = orchestration_fixture();
            let cases = fixture["chatMappings"].as_array().unwrap();
            assert_eq!(cases.len(), 9);

            for case in cases {
                respond_with_chat_mapping(&script, case);
                let chat_id = value_i64(case.pointer("/chat/id")).unwrap();
                let chat = gateway.chat_by_id(chat_id).await.unwrap().unwrap();
                assert_eq!(
                    serde_json::to_value(chat.kind).unwrap(),
                    case["expectedKind"],
                    "{}",
                    case["name"]
                );
                assert_eq!(chat.archived, case["expectedArchived"].as_bool().unwrap());
                assert_eq!(
                    chat.member_count.map(Value::from).unwrap_or(Value::Null),
                    case["expectedMemberCount"]
                );
                assert_eq!(
                    serde_json::to_value(chat.capabilities.role).unwrap(),
                    case["expectedRole"]
                );
                assert_eq!(
                    chat.capabilities.can_delete_others,
                    case["expectedDeleteOthers"].as_bool().unwrap()
                );
                assert_eq!(
                    chat.capabilities.can_clear_for_everyone,
                    case["expectedClear"].as_bool().unwrap()
                );
                assert_eq!(
                    chat.capabilities.can_remove_for_self,
                    case["expectedRemove"].as_bool().unwrap()
                );
                assert_eq!(
                    chat.capabilities.can_delete_group,
                    case["expectedDeleteGroup"].as_bool().unwrap()
                );
                assert_eq!(
                    chat.capabilities.can_delete_by_sender,
                    case["expectedDeleteBySender"].as_bool().unwrap()
                );
                assert_eq!(
                    chat.capabilities.can_leave_chat,
                    case["expectedLeave"].as_bool().unwrap()
                );
            }

            assert_eq!(
                script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == "getChat")
                    .count(),
                9
            );
            script.assert_drained();
        });
    }

    #[test]
    fn scripted_tdjson_drives_every_production_conversation_state_branch() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            let direct = |id| json!({ "@type": "chatTypePrivate", "user_id": id + 5000 });
            let outgoing = json!({ "@type": "message", "id": 1, "is_outgoing": true });
            let incoming = json!({ "@type": "message", "id": 2, "is_outgoing": false });

            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(1201, "Synthetic active", direct(1201), outgoing.clone()),
                    None,
                    None,
                    None,
                )
                .await,
                ConversationState::Active
            );
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        1202,
                        "Synthetic secret awaiting",
                        json!({ "@type": "chatTypeSecret", "secret_chat_id": 4202 }),
                        incoming.clone(),
                    ),
                    None,
                    None,
                    None,
                )
                .await,
                ConversationState::AwaitingReply
            );
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(1203, "Synthetic empty", direct(1203), Value::Null),
                    None,
                    Some(json!({ "@type": "messages", "messages": [] })),
                    None,
                )
                .await,
                ConversationState::Empty
            );
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(1204, "Synthetic unknown history", direct(1204), Value::Null),
                    None,
                    Some(json!({
                        "@type": "error",
                        "code": 500,
                        "message": "SYNTHETIC_HISTORY_UNAVAILABLE"
                    })),
                    None,
                )
                .await,
                ConversationState::Unknown
            );
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(1205, "Synthetic history active", direct(1205), Value::Null),
                    None,
                    Some(json!({
                        "@type": "messages",
                        "messages": [null, outgoing.clone()]
                    })),
                    None,
                )
                .await,
                ConversationState::Active
            );

            gateway.own_user_id.store(0, Ordering::Release);
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        1206,
                        "Synthetic account unknown",
                        direct(1206),
                        incoming.clone()
                    ),
                    None,
                    None,
                    None,
                )
                .await,
                ConversationState::AwaitingReply
            );
            gateway.own_user_id.store(42, Ordering::Release);

            for (chat_id, response) in [
                (
                    1207,
                    json!({ "@type": "foundChatMessages", "total_count": 1, "messages": [] }),
                ),
                (
                    1208,
                    json!({
                        "@type": "foundChatMessages",
                        "total_count": 0,
                        "messages": [{ "@type": "message", "id": 3 }]
                    }),
                ),
            ] {
                assert_eq!(
                    map_conversation_case(
                        &gateway,
                        &script,
                        visible_chat(
                            chat_id,
                            "Synthetic prior reply",
                            direct(chat_id),
                            incoming.clone(),
                        ),
                        None,
                        None,
                        Some(response),
                    )
                    .await,
                    ConversationState::AwaitingReply
                );
            }
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        1209,
                        "Synthetic search unavailable",
                        direct(1209),
                        incoming.clone()
                    ),
                    None,
                    None,
                    Some(json!({
                        "@type": "error",
                        "code": 500,
                        "message": "SYNTHETIC_SEARCH_UNAVAILABLE"
                    })),
                )
                .await,
                ConversationState::AwaitingReply
            );
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        1210,
                        "Synthetic never replied",
                        direct(1210),
                        incoming.clone()
                    ),
                    None,
                    None,
                    Some(json!({
                        "@type": "foundChatMessages",
                        "total_count": 0,
                        "messages": []
                    })),
                )
                .await,
                ConversationState::NeverReplied
            );

            let member_group = 3211;
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        -1211,
                        "Synthetic member never replied",
                        json!({ "@type": "chatTypeSupergroup", "supergroup_id": member_group }),
                        incoming.clone(),
                    ),
                    Some((
                        json!({ "@type": "getSupergroup", "supergroup_id": member_group }),
                        json!({
                            "@type": "supergroup",
                            "id": member_group,
                            "is_channel": false,
                            "member_count": 5,
                            "status": { "@type": "chatMemberStatusMember" }
                        }),
                    )),
                    None,
                    Some(json!({
                        "@type": "foundChatMessages",
                        "total_count": 0,
                        "messages": []
                    })),
                )
                .await,
                ConversationState::NeverReplied
            );

            let admin_group = 3212;
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        -1212,
                        "Synthetic admin unknown",
                        json!({ "@type": "chatTypeSupergroup", "supergroup_id": admin_group }),
                        incoming,
                    ),
                    Some((
                        json!({ "@type": "getSupergroup", "supergroup_id": admin_group }),
                        json!({
                            "@type": "supergroup",
                            "id": admin_group,
                            "is_channel": false,
                            "member_count": 6,
                            "status": {
                                "@type": "chatMemberStatusAdministrator",
                                "rights": { "can_delete_messages": false }
                            }
                        }),
                    )),
                    None,
                    Some(json!({
                        "@type": "foundChatMessages",
                        "total_count": 0,
                        "messages": []
                    })),
                )
                .await,
                ConversationState::Unknown
            );

            let channel_group = 3213;
            assert_eq!(
                map_conversation_case(
                    &gateway,
                    &script,
                    visible_chat(
                        -1213,
                        "Synthetic channel unknown",
                        json!({ "@type": "chatTypeSupergroup", "supergroup_id": channel_group }),
                        Value::Null,
                    ),
                    Some((
                        json!({ "@type": "getSupergroup", "supergroup_id": channel_group }),
                        json!({
                            "@type": "supergroup",
                            "id": channel_group,
                            "is_channel": true,
                            "member_count": 7,
                            "status": { "@type": "chatMemberStatusMember" }
                        }),
                    )),
                    None,
                    None,
                )
                .await,
                ConversationState::Unknown
            );

            assert_eq!(
                script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == "getChat")
                    .count(),
                13
            );
            script.assert_drained();
        });
    }

    #[test]
    fn scripted_tdjson_drives_production_message_mapping_properties() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            let cases = fixture("message-content");
            let cases = cases.as_array().unwrap();
            let message_ids = (0..cases.len())
                .map(|index| 6001 + i64::try_from(index).unwrap())
                .collect::<Vec<_>>();
            let messages = cases
                .iter()
                .enumerate()
                .map(|(index, case)| {
                    let message_id = message_ids[index];
                    json!({
                        "@type": "message",
                        "id": message_id,
                        "chat_id": 1101,
                        "date": 1_700_000_000 + i64::try_from(index).unwrap(),
                        "is_outgoing": true,
                        "is_pinned": index == 2,
                        "media_album_id": if index == 1 { "8801" } else { "0" },
                        "sender_id": { "@type": "messageSenderUser", "user_id": 42 },
                        "content": case["content"].clone()
                    })
                })
                .collect::<Vec<_>>();
            script.respond(
                json!({
                    "@type": "getMessages",
                    "chat_id": 1101,
                    "message_ids": message_ids
                }),
                json!({ "@type": "messages", "messages": messages }),
            );
            for (index, message_id) in message_ids.iter().enumerate() {
                let reach = match index {
                    0 => DeletionReach::Everyone,
                    1 => DeletionReach::SelfOnly,
                    _ => DeletionReach::None,
                };
                respond_with_reach(&script, 1101, *message_id, reach);
            }

            let refs = message_ids
                .iter()
                .map(|message_id| (1101, *message_id))
                .collect::<Vec<_>>();
            let mapped = gateway.messages_by_ids(&refs).await.unwrap();
            assert_eq!(mapped.len(), cases.len());
            for (index, message) in mapped.iter().enumerate() {
                assert_eq!(
                    serde_json::to_value(message.content_kind).unwrap(),
                    cases[index]["expectedKind"]
                );
                assert_eq!(
                    message.preview,
                    cases[index]["expectedPreview"].as_str().unwrap()
                );
                assert_eq!(message.sender_name, "You");
                assert_eq!(message.album_id, (index == 1).then_some(8801));
                assert_eq!(message.is_pinned, index == 2);
                assert_eq!(
                    message.deletion_reach,
                    match index {
                        0 => DeletionReach::Everyone,
                        1 => DeletionReach::SelfOnly,
                        _ => DeletionReach::None,
                    }
                );
            }
            script.assert_drained();
        });
    }

    #[test]
    fn messages_by_ids_rejects_responses_that_do_not_exactly_match_the_request() {
        tauri::async_runtime::block_on(async {
            let requested = vec![(1101, 7011), (1101, 7012)];
            let valid_first = raw_text_message(1101, 7011, 1_700_000_001, true, false, 42, "one");
            let foreign = raw_text_message(1101, 7999, 1_700_000_003, true, false, 42, "foreign");

            for (name, response) in [
                (
                    "foreign message",
                    json!({
                        "@type": "messages",
                        "messages": [valid_first.clone(), foreign]
                    }),
                ),
                (
                    "duplicate message",
                    json!({
                        "@type": "messages",
                        "messages": [valid_first.clone(), valid_first.clone()]
                    }),
                ),
                (
                    "missing message",
                    json!({
                        "@type": "messages",
                        "messages": [valid_first.clone()]
                    }),
                ),
                (
                    "null message",
                    json!({
                        "@type": "messages",
                        "messages": [valid_first.clone(), null]
                    }),
                ),
            ] {
                let (gateway, script, _directory) = scripted_gateway();
                script.respond(
                    json!({
                        "@type": "getMessages",
                        "chat_id": 1101,
                        "message_ids": [7011, 7012]
                    }),
                    response,
                );

                let error = gateway.messages_by_ids(&requested).await.unwrap_err();
                assert!(
                    error.to_string().contains("TDLIB_RESPONSE_MISMATCH"),
                    "{name}: {error}"
                );
                assert_eq!(
                    script
                        .traces()
                        .iter()
                        .filter(|trace| trace.kind == "getMessageProperties")
                        .count(),
                    0,
                    "{name} must fail before mapping or property lookup"
                );
                script.assert_drained();
            }
        });
    }

    #[test]
    fn messages_by_ids_preserves_request_order_after_exact_validation() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            let first = raw_text_message(1101, 7011, 1_700_000_001, true, false, 42, "one");
            let second = raw_text_message(1101, 7012, 1_700_000_002, true, false, 42, "two");
            let third = raw_text_message(1102, 7021, 1_700_000_003, true, false, 42, "three");
            script.respond(
                json!({
                    "@type": "getMessages",
                    "chat_id": 1101,
                    "message_ids": [7011, 7012]
                }),
                json!({ "@type": "messages", "messages": [second, first] }),
            );
            script.respond(
                json!({
                    "@type": "getMessages",
                    "chat_id": 1102,
                    "message_ids": [7021]
                }),
                json!({ "@type": "messages", "messages": [third] }),
            );
            respond_with_reach(&script, 1101, 7011, DeletionReach::Everyone);
            respond_with_reach(&script, 1102, 7021, DeletionReach::Everyone);
            respond_with_reach(&script, 1101, 7012, DeletionReach::Everyone);

            let messages = gateway
                .messages_by_ids(&[(1101, 7011), (1102, 7021), (1101, 7012)])
                .await
                .unwrap();

            assert_eq!(
                messages
                    .iter()
                    .map(|message| (message.chat_id, message.message_id))
                    .collect::<Vec<_>>(),
                vec![(1101, 7011), (1102, 7021), (1101, 7012)]
            );
            script.assert_drained();
        });
    }

    #[test]
    fn chat_by_id_rejects_a_get_chat_response_for_another_chat() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            script.respond(
                json!({ "@type": "getChat", "chat_id": 1301 }),
                visible_chat(
                    1302,
                    "Foreign chat",
                    json!({ "@type": "chatTypePrivate", "user_id": 6302 }),
                    json!({ "@type": "message", "id": 1, "is_outgoing": true }),
                ),
            );

            let error = gateway.chat_by_id(1301).await.unwrap_err();
            assert!(error.to_string().contains("TDLIB_RESPONSE_MISMATCH"));
            assert!(gateway.chat_summary_cache.read().await.is_none());
            script.assert_drained();
        });
    }

    #[test]
    fn chat_mapping_rejects_group_detail_responses_for_another_group() {
        tauri::async_runtime::block_on(async {
            for (chat_id, chat_type, detail_request, detail_response) in [
                (
                    -1401,
                    json!({ "@type": "chatTypeBasicGroup", "basic_group_id": 3401 }),
                    json!({ "@type": "getBasicGroup", "basic_group_id": 3401 }),
                    json!({
                        "@type": "basicGroup",
                        "id": 3499,
                        "member_count": 3,
                        "status": { "@type": "chatMemberStatusMember" }
                    }),
                ),
                (
                    -1402,
                    json!({ "@type": "chatTypeSupergroup", "supergroup_id": 3402 }),
                    json!({ "@type": "getSupergroup", "supergroup_id": 3402 }),
                    json!({
                        "@type": "supergroup",
                        "id": 3499,
                        "is_channel": false,
                        "member_count": 3,
                        "status": { "@type": "chatMemberStatusMember" }
                    }),
                ),
            ] {
                let (gateway, script, _directory) = scripted_gateway();
                script.respond(
                    json!({ "@type": "getChat", "chat_id": chat_id }),
                    visible_chat(
                        chat_id,
                        "Requested group",
                        chat_type,
                        json!({ "@type": "message", "id": 1, "is_outgoing": true }),
                    ),
                );
                script.respond(detail_request, detail_response);

                let error = gateway.chat_by_id(chat_id).await.unwrap_err();
                assert!(error.to_string().contains("TDLIB_RESPONSE_MISMATCH"));
                script.assert_drained();
            }
        });
    }

    #[test]
    fn scripted_tdjson_drives_auth_transitions_without_exposing_submitted_secrets() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, directory) = scripted_gateway();
            let profile = directory.path().join("synthetic-profile");
            script.respond(
                json!({
                    "@type": "setTdlibParameters",
                    "use_test_dc": true,
                    "database_directory": profile.join("database").to_string_lossy(),
                    "files_directory": profile.join("files").to_string_lossy(),
                    "database_encryption_key": BASE64.encode([0x31; 32]),
                    "use_file_database": true,
                    "use_chat_info_database": true,
                    "use_message_database": true,
                    "use_secret_chats": true,
                    "api_id": 7,
                    "api_hash": "synthetic-api-value",
                    "system_language_code": "en-US",
                    "device_model": "Mac",
                    "system_version": std::env::consts::OS,
                    "application_version": env!("CARGO_PKG_VERSION")
                }),
                json!({ "@type": "ok" }),
            );
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitTdlibParameters" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::Initializing).await;

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitPhoneNumber" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::WaitingForPhone).await;
            script.respond(
                json!({
                    "@type": "requestQrCodeAuthentication",
                    "other_user_ids": []
                }),
                json!({ "@type": "ok" }),
            );
            gateway.request_qr_auth().await.unwrap();
            script.respond(
                json!({
                    "@type": "setAuthenticationPhoneNumber",
                    "phone_number": "synthetic-value",
                    "settings": null
                }),
                json!({ "@type": "ok" }),
            );
            gateway.submit_phone("synthetic-value").await.unwrap();

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitEmailAddress" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::WaitingForEmailAddress).await;
            script.respond(
                json!({
                    "@type": "setAuthenticationEmailAddress",
                    "email_address": "synthetic@example.invalid"
                }),
                json!({ "@type": "ok" }),
            );
            gateway
                .submit_email_address("synthetic@example.invalid")
                .await
                .unwrap();

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": {
                    "@type": "authorizationStateWaitEmailCode",
                    "code_info": { "email_address_pattern": "synthetic-pattern" }
                }
            }));
            let email = wait_for_auth_stage(&gateway, AuthStage::WaitingForEmailCode).await;
            assert_eq!(email.hint.as_deref(), Some("synthetic-pattern"));
            script.respond(
                json!({
                    "@type": "checkAuthenticationEmailCode",
                    "code": {
                        "@type": "emailAddressAuthenticationCode",
                        "code": "synthetic-value"
                    }
                }),
                json!({ "@type": "ok" }),
            );
            gateway.submit_email_code("synthetic-value").await.unwrap();

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitCode" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::WaitingForCode).await;
            script.respond(
                json!({
                    "@type": "checkAuthenticationCode",
                    "code": "synthetic-value"
                }),
                json!({ "@type": "ok" }),
            );
            gateway.submit_code("synthetic-value").await.unwrap();

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": {
                    "@type": "authorizationStateWaitPassword",
                    "password_hint": "synthetic hint"
                }
            }));
            let password = wait_for_auth_stage(&gateway, AuthStage::WaitingForPassword).await;
            assert_eq!(password.hint.as_deref(), Some("synthetic hint"));
            script.respond(
                json!({
                    "@type": "checkAuthenticationPassword",
                    "password": "synthetic-value"
                }),
                json!({ "@type": "ok" }),
            );
            gateway.submit_password("synthetic-value").await.unwrap();
            assert!(
                !serde_json::to_string(&gateway.auth())
                    .unwrap()
                    .contains("synthetic-value")
            );

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": {
                    "@type": "authorizationStateWaitOtherDeviceConfirmation",
                    "link": "synthetic-device-link"
                }
            }));
            let other = wait_for_auth_stage(&gateway, AuthStage::WaitingForOtherDevice).await;
            assert_eq!(other.qr_link.as_deref(), Some("synthetic-device-link"));

            script.respond(
                json!({ "@type": "getMe" }),
                json!({
                    "@type": "user",
                    "id": 42,
                    "first_name": "Synthetic",
                    "last_name": "Account"
                }),
            );
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::Ready).await;
            tokio::time::timeout(SCRIPTED_WAIT, async {
                loop {
                    if gateway.info().account_label == "Synthetic Account" {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("ready state resolves the synthetic account label");

            for (state, expected, hint) in [
                (
                    "authorizationStateLoggingOut",
                    AuthStage::LoggingOut,
                    "Closing the encrypted Telegram session…",
                ),
                (
                    "authorizationStateClosed",
                    AuthStage::Closed,
                    "The Telegram session is closed.",
                ),
                (
                    "authorizationStateClosing",
                    AuthStage::LoggingOut,
                    "Closing the encrypted Telegram session…",
                ),
                (
                    "authorizationStateWaitRegistration",
                    AuthStage::Error,
                    "Retract only signs in to existing accounts; finish registration in an official Telegram app.",
                ),
                (
                    "authorizationStateWaitPremiumPurchase",
                    AuthStage::Error,
                    "Telegram requires an account action that Retract cannot complete. Use an official client, then retry.",
                ),
                (
                    "authorizationStateSyntheticUnsupported",
                    AuthStage::Error,
                    "TDLib returned an unsupported authorization state.",
                ),
            ] {
                script.emit_update(json!({
                    "@type": "updateAuthorizationState",
                    "authorization_state": { "@type": state }
                }));
                wait_for_auth_snapshot(&gateway, expected, hint).await;
            }

            let traces = script.traces();
            let trace_debug = format!("{traces:?}");
            for secret in [
                "synthetic-value",
                "synthetic-api-value",
                "synthetic@example.invalid",
                "MTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTE=",
            ] {
                assert!(
                    !trace_debug.contains(secret),
                    "content-free scripted trace exposed a submitted secret"
                );
            }
            let kinds = traces
                .into_iter()
                .map(|trace| trace.kind)
                .collect::<Vec<_>>();
            for expected in [
                "setTdlibParameters",
                "requestQrCodeAuthentication",
                "setAuthenticationPhoneNumber",
                "setAuthenticationEmailAddress",
                "checkAuthenticationEmailCode",
                "checkAuthenticationCode",
                "checkAuthenticationPassword",
                "getMe",
            ] {
                assert_eq!(
                    kinds
                        .iter()
                        .filter(|kind| kind.as_str() == expected)
                        .count(),
                    1
                );
            }
            script.assert_drained();
        });
    }

    #[test]
    fn authorization_ready_waits_for_valid_get_me_and_rejects_malformed_or_failed_results() {
        tauri::async_runtime::block_on(async {
            for response in [
                json!({ "@type": "user", "id": 0, "first_name": "Display only" }),
                json!({ "@type": "user", "id": 42.5, "first_name": "Malformed" }),
                json!({ "@type": "chat", "id": 42, "title": "Not an account" }),
                json!({ "@type": "user", "id": "042", "first_name": "Noncanonical" }),
                json!({ "@type": "user", "id": "+42", "first_name": "Noncanonical" }),
                json!({ "@type": "error", "code": 500, "message": "SYNTHETIC_FAILURE" }),
            ] {
                let (gateway, script, _directory) = unverified_scripted_gateway(None, false);
                let mut completed = gateway.identity_attempt_completed.subscribe();
                script.respond(json!({ "@type": "getMe" }), response);
                script.emit_update(json!({
                    "@type": "updateAuthorizationState",
                    "authorization_state": { "@type": "authorizationStateReady" }
                }));
                wait_for_auth_stage(&gateway, AuthStage::Ready).await;
                wait_for_request_count(&script, "getMe", 1).await;
                wait_for_identity_attempt(&mut completed).await;
                assert_eq!(gateway.verified_identity(), None);
                assert_eq!(gateway.active_context(), None);
                assert!(gateway.ensure_ready().is_err());
                assert!(
                    script
                        .traces()
                        .iter()
                        .all(|trace| !matches!(trace.kind.as_str(), "getChats" | "loadChats"))
                );
                script.assert_drained();
            }
        });
    }

    #[test]
    fn failed_get_me_can_retry_within_the_same_authenticated_session() {
        use crate::providers::telegram::identity::IdentityVerificationStatus;
        use retract_domain::{ErrorCode, SafeError};
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = unverified_scripted_gateway(None, false);
            let mut completed = gateway.identity_attempt_completed.subscribe();
            assert!(gateway.retry_identity_verification().is_err());
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Unavailable
            );
            let first = script.delay_response(json!({ "@type": "getMe" }));
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            wait_for_request_count(&script, "getMe", 1).await;
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Pending
            );
            gateway.retry_identity_verification().unwrap();
            gateway
                .process_authorization_state(&json!({ "@type": "authorizationStateReady" }))
                .await;
            first.respond(
                json!({ "@type": "error", "code": 500, "message": "PRIVATE_RAW_PROVIDER_DETAIL" }),
            );
            let generation = wait_for_identity_attempt(&mut completed).await;
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Failed {
                    diagnostic: SafeError {
                        code: ErrorCode::IdentityUnavailable,
                        retry_at: None
                    },
                }
            );
            let status_json =
                serde_json::to_string(&gateway.identity_verification_status()).unwrap();
            assert!(!status_json.contains("PRIVATE_RAW_PROVIDER_DETAIL"));
            assert_eq!(gateway.verified_identity(), None);
            assert_eq!(gateway.active_context(), None);

            let retry = script.delay_response(json!({ "@type": "getMe" }));
            gateway.retry_identity_verification().unwrap();
            gateway.retry_identity_verification().unwrap();
            wait_for_request_count(&script, "getMe", 2).await;
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Pending
            );
            gateway
                .process_authorization_state(&json!({ "@type": "authorizationStateReady" }))
                .await;
            retry.respond(json!({ "@type": "user", "id": 42, "first_name": "Recovered account" }));
            assert_eq!(wait_for_identity_attempt(&mut completed).await, generation);
            let identity = gateway.verified_identity().unwrap();
            assert_eq!(identity.user_id, 42);
            assert_eq!(identity.session_generation, generation);
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Ready
            );
            assert_eq!(gateway.info().account_label, "Recovered account");
            gateway.retry_identity_verification().unwrap();
            assert_eq!(script.traces().len(), 2);
            script.assert_drained();

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitPhoneNumber" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::WaitingForPhone).await;
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Unavailable
            );
            assert!(gateway.retry_identity_verification().is_err());
            assert_eq!(gateway.verified_identity(), None);
        });
    }

    #[test]
    fn failed_identity_mapping_can_retry_and_publish_only_after_durable_success() {
        use crate::providers::telegram::identity::IdentityVerificationStatus;
        use retract_domain::{ErrorCode, SafeError};
        tauri::async_runtime::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let profile = directory.path().join("foundation");
            let store = FoundationStore::open_with_test_key_and_payload_validator(
                profile.clone(),
                StoreBinding {
                    provider: telegram_provider_key(),
                    profile: "retry-identity-map".into(),
                },
                [0x72; 32],
                Arc::new(TelegramPayloadValidator),
            )
            .unwrap();
            let unavailable = directory.path().join("unavailable-foundation");
            std::fs::rename(&profile, &unavailable).unwrap();
            let (gateway, script, _directory) =
                unverified_scripted_gateway(Some(Arc::clone(&store)), false);
            let mut completed = gateway.identity_attempt_completed.subscribe();
            let me = json!({ "@type": "user", "id": 42, "first_name": "Persisted after retry" });
            script.respond(json!({ "@type": "getMe" }), me.clone());
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            let generation = wait_for_identity_attempt(&mut completed).await;
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Failed {
                    diagnostic: SafeError {
                        code: ErrorCode::StatePersistenceFailed,
                        retry_at: None
                    },
                }
            );
            assert_eq!(gateway.verified_identity(), None);
            assert_eq!(gateway.active_context(), None);
            assert!(store.snapshot().unwrap().identities.is_empty());
            assert!(gateway.ensure_ready().is_err());

            std::fs::rename(&unavailable, &profile).unwrap();
            script.respond(json!({ "@type": "getMe" }), me);
            gateway.retry_identity_verification().unwrap();
            assert_eq!(wait_for_identity_attempt(&mut completed).await, generation);
            let identity = gateway.verified_identity().unwrap();
            let context = gateway.active_context().unwrap();
            assert_eq!(identity.session_generation, generation);
            assert_eq!(context.session_generation, generation);
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Ready
            );
            let snapshot = store.snapshot().unwrap();
            assert_eq!(snapshot.identities.len(), 1);
            assert_eq!(snapshot.sources.len(), 1);
            assert_eq!(snapshot.sources[0].scope(), context.scope);
            assert_eq!(gateway.info().account_label, "Persisted after retry");
            assert!(gateway.ensure_ready().is_ok());
            assert_eq!(script.traces().len(), 2);
            script.assert_drained();
        });
    }

    #[test]
    fn delayed_get_me_does_not_block_sign_out_invalidation_or_publish_stale_identity() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = unverified_scripted_gateway(None, false);
            let mut completed = gateway.identity_attempt_completed.subscribe();
            let delayed = script.delay_response(json!({ "@type": "getMe" }));
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            wait_for_request_count(&script, "getMe", 1).await;
            assert_eq!(gateway.verified_identity(), None);

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateLoggingOut" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::LoggingOut).await;
            delayed.respond(json!({
                "@type": "user",
                "id": 42,
                "first_name": "Old account"
            }));
            wait_for_identity_attempt(&mut completed).await;
            assert_eq!(gateway.verified_identity(), None);
            assert_eq!(gateway.active_context(), None);
            assert_eq!(gateway.info().account_label, "Telegram account");
            script.assert_drained();
        });
    }

    #[test]
    fn initial_and_duplicate_ready_are_idempotent_but_nonready_to_ready_is_a_new_generation() {
        tauri::async_runtime::block_on(async {
            let (client, script) = TdJsonClient::scripted();
            script.respond(
                json!({ "@type": "getAuthorizationState" }),
                json!({ "@type": "authorizationStateReady" }),
            );
            let delayed = script.delay_response(json!({ "@type": "getMe" }));
            let directory = tempfile::tempdir().unwrap();
            let gateway = LiveGateway::connect_scripted(
                LiveGatewayConfig::new(
                    7,
                    Zeroizing::new("synthetic-api-value".into()),
                    true,
                    directory.path().join("synthetic-profile"),
                    [0x31; 32],
                ),
                client,
                None,
                None,
                true,
            );
            // Let the spawned initial authorization query reach its delayed
            // identity lookup before injecting duplicate/transition updates.
            // Otherwise this test can finish before that query is scheduled.
            wait_for_request_count(&script, "getMe", 1).await;
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            wait_for_request_count(&script, "getMe", 1).await;
            assert_eq!(
                script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == "getMe")
                    .count(),
                1
            );
            delayed.respond(json!({
                "@type": "user",
                "id": 42,
                "first_name": "First account"
            }));
            let first = wait_for_verified_identity(&gateway).await;

            gateway.catalog_loaded.store(true, Ordering::Release);
            gateway
                .process_authorization_state(&json!({ "@type": "authorizationStateReady" }))
                .await;
            assert!(gateway.catalog_loaded.load(Ordering::Acquire));
            assert_eq!(gateway.verified_identity(), Some(first.clone()));

            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitPhoneNumber" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::WaitingForPhone).await;
            script.respond(
                json!({ "@type": "getMe" }),
                json!({ "@type": "user", "id": 42, "first_name": "First account" }),
            );
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            let second = wait_for_verified_identity(&gateway).await;
            assert_ne!(first.session_generation, second.session_generation);
            assert_eq!(second.user_id, 42);
            wait_for_request_count(&script, "getMe", 2).await;
            script.assert_drained();
        });
    }

    #[test]
    fn a_pending_old_account_lookup_cannot_replace_a_reconnected_account() {
        tauri::async_runtime::block_on(async {
            let store_directory = tempfile::tempdir().unwrap();
            let store = FoundationStore::open_with_test_key_and_payload_validator(
                store_directory.path().join("foundation"),
                StoreBinding {
                    provider: telegram_provider_key(),
                    profile: "pending-account-switch".into(),
                },
                [0x73; 32],
                Arc::new(TelegramPayloadValidator),
            )
            .unwrap();
            let (gateway, script, _directory) = unverified_scripted_gateway(Some(store), false);
            let mut completed = gateway.identity_attempt_completed.subscribe();
            let delayed_old = script.delay_response(json!({ "@type": "getMe" }));
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            wait_for_request_count(&script, "getMe", 1).await;
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateWaitPhoneNumber" }
            }));
            wait_for_auth_stage(&gateway, AuthStage::WaitingForPhone).await;

            script.respond(
                json!({ "@type": "getMe" }),
                json!({ "@type": "user", "id": 43, "first_name": "New account" }),
            );
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            let current = wait_for_verified_identity(&gateway).await;
            assert_eq!(
                wait_for_identity_attempt(&mut completed).await,
                current.session_generation
            );
            assert_eq!(current.user_id, 43);
            let current_context = gateway
                .active_context()
                .expect("new account durably mapped");

            delayed_old.respond(json!({
                "@type": "user",
                "id": 42,
                "first_name": "Old account"
            }));
            let old_generation = wait_for_identity_attempt(&mut completed).await;
            assert_ne!(old_generation, current.session_generation);
            assert_eq!(gateway.verified_identity(), Some(current));
            assert_eq!(gateway.active_context(), Some(current_context));
            assert_eq!(
                gateway.identity_verification_status(),
                IdentityVerificationStatus::Ready
            );
            assert_eq!(gateway.info().account_label, "New account");
            script.assert_drained();
        });
    }

    #[test]
    fn tdjson_identity_is_persisted_before_active_context_publication() {
        tauri::async_runtime::block_on(async {
            let store_directory = tempfile::tempdir().unwrap();
            let store = FoundationStore::open_with_test_key_and_payload_validator(
                store_directory.path().join("foundation"),
                StoreBinding {
                    provider: telegram_provider_key(),
                    profile: "tdjson-identity".into(),
                },
                [0x62; 32],
                Arc::new(TelegramPayloadValidator),
            )
            .unwrap();
            let (gateway, script, _directory) =
                unverified_scripted_gateway(Some(Arc::clone(&store)), false);
            script.respond(
                json!({ "@type": "getMe" }),
                json!({
                    "@type": "user",
                    "id": "9007199254740993",
                    "first_name": "Persisted",
                    "last_name": "Account",
                    "usernames": { "active_usernames": ["persisted_account"] }
                }),
            );
            script.emit_update(json!({
                "@type": "updateAuthorizationState",
                "authorization_state": { "@type": "authorizationStateReady" }
            }));
            let identity = wait_for_verified_identity(&gateway).await;
            assert_eq!(identity.user_id, 9_007_199_254_740_993);
            let context = gateway.active_context().expect("persisted active context");
            assert_eq!(context.session_generation, identity.session_generation);
            let snapshot = store.snapshot().unwrap();
            assert_eq!(snapshot.identities.len(), 1);
            assert_eq!(snapshot.sources.len(), 1);
            assert_eq!(snapshot.sources[0].scope(), context.scope);
            script.assert_drained();
        });
    }

    #[test]
    fn scripted_tdjson_characterizes_catalog_cache_dedup_and_dirty_refresh() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            let fixture = orchestration_fixture();
            let cases = fixture["chatMappings"].as_array().unwrap();
            let selected = [&cases[0], &cases[2], &cases[8]];

            for list in [
                json!({ "@type": "chatListMain" }),
                json!({ "@type": "chatListArchive" }),
            ] {
                let request = json!({
                    "@type": "loadChats",
                    "chat_list": list,
                    "limit": 100
                });
                script.respond(request.clone(), json!({ "@type": "ok" }));
                script.respond(
                    request,
                    json!({ "@type": "error", "code": 404, "message": "SYNTHETIC_END" }),
                );
            }
            script.respond(
                json!({ "@type": "getChats", "chat_list": null, "limit": 10000 }),
                json!({ "@type": "chats", "chat_ids": [1101, -1103, -1109, 1101] }),
            );
            script.respond(
                json!({
                    "@type": "getChats",
                    "chat_list": { "@type": "chatListArchive" },
                    "limit": 10000
                }),
                json!({ "@type": "chats", "chat_ids": [-1103] }),
            );
            for case in selected {
                respond_with_chat_mapping(&script, case);
            }

            let first = gateway.chats().await.unwrap();
            assert_eq!(first.len(), 3);
            assert_eq!(
                first
                    .iter()
                    .map(|chat| chat.id)
                    .collect::<HashSet<_>>()
                    .len(),
                3
            );
            assert_eq!(
                first
                    .iter()
                    .map(|chat| chat.title.as_str())
                    .collect::<Vec<_>>(),
                [
                    "Synthetic basic owner",
                    "Synthetic channel member",
                    "Synthetic direct"
                ]
            );
            assert_eq!(gateway.catalog_progress().phase, "ready");
            assert_eq!(gateway.catalog_progress().total, 3);
            assert_eq!(gateway.catalog_progress().processed, 3);
            let initial_trace_count = script.traces().len();
            assert_eq!(gateway.chats().await.unwrap(), first);
            assert_eq!(script.traces().len(), initial_trace_count);

            let mut changed = cases[0]["chat"].clone();
            changed["title"] = Value::String("Synthetic direct refreshed".into());
            script.respond(json!({ "@type": "getChat", "chat_id": 1101 }), changed);
            script.emit_update(json!({
                "@type": "updateChatTitle",
                "chat_id": 1101,
                "title": "Synthetic direct refreshed"
            }));
            wait_for_dirty_chat(&gateway, 1101).await;
            let refreshed = gateway.chats().await.unwrap();
            assert!(
                refreshed
                    .iter()
                    .any(|chat| chat.id == 1101 && chat.title == "Synthetic direct refreshed")
            );

            script.respond(
                json!({ "@type": "getChat", "chat_id": -1109 }),
                json!({ "@type": "error", "code": 404, "message": "SYNTHETIC_MISSING" }),
            );
            assert!(gateway.chat_by_id(-1109).await.unwrap().is_none());
            assert!(
                gateway
                    .chats()
                    .await
                    .unwrap()
                    .iter()
                    .all(|chat| chat.id != -1109)
            );

            let traces = script.traces();
            assert_eq!(
                traces
                    .iter()
                    .filter(|trace| trace.kind == "loadChats")
                    .count(),
                4
            );
            assert_eq!(
                traces
                    .iter()
                    .filter(|trace| trace.kind == "getChats")
                    .count(),
                2
            );
            assert_eq!(
                traces
                    .iter()
                    .filter(|trace| trace.kind == "getChat" && trace.chat_id == Some(1101))
                    .count(),
                2
            );
            script.assert_drained();
        });
    }

    #[test]
    fn scripted_tdjson_targets_cached_chat_refresh_for_every_dirty_update_class() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            *gateway.chat_summary_cache.write().await = Some(vec![ChatSummary {
                id: 1101,
                title: "Synthetic cached chat".into(),
                kind: ChatKind::Direct,
                archived: false,
                member_count: None,
                conversation_state: ConversationState::Active,
                capabilities: ChatCapabilities {
                    role: ChatRole::Member,
                    can_delete_others: false,
                    can_clear_for_everyone: false,
                    can_remove_for_self: true,
                    can_delete_group: false,
                    can_delete_by_sender: false,
                    can_leave_chat: false,
                },
                avatar_seed: 1,
            }]);
            gateway
                .group_chat_ids
                .write()
                .await
                .extend([((false, 2101), 1101), ((true, 3101), 1101)]);

            let updates = [
                (
                    "new chat",
                    json!({ "@type": "updateNewChat", "chat": { "id": 1101 } }),
                ),
                (
                    "title",
                    json!({ "@type": "updateChatTitle", "chat_id": 1101 }),
                ),
                (
                    "position",
                    json!({ "@type": "updateChatPosition", "chat_id": 1101 }),
                ),
                (
                    "last message",
                    json!({ "@type": "updateChatLastMessage", "chat_id": 1101 }),
                ),
                (
                    "added list",
                    json!({ "@type": "updateChatAddedToList", "chat_id": 1101 }),
                ),
                (
                    "removed list",
                    json!({ "@type": "updateChatRemovedFromList", "chat_id": 1101 }),
                ),
                (
                    "permissions",
                    json!({ "@type": "updateChatPermissions", "chat_id": 1101 }),
                ),
                (
                    "deleted messages",
                    json!({ "@type": "updateDeleteMessages", "chat_id": 1101 }),
                ),
                (
                    "basic group",
                    json!({
                        "@type": "updateBasicGroup",
                        "basic_group": { "id": 2101 }
                    }),
                ),
                (
                    "supergroup",
                    json!({
                        "@type": "updateSupergroup",
                        "supergroup": { "id": 3101 }
                    }),
                ),
            ];

            for (index, (label, update)) in updates.into_iter().enumerate() {
                let title = format!("Synthetic targeted refresh {index}");
                script.respond(
                    json!({ "@type": "getChat", "chat_id": 1101 }),
                    visible_chat(
                        1101,
                        &title,
                        json!({ "@type": "chatTypePrivate", "user_id": 4101 }),
                        json!({ "@type": "message", "id": 1, "is_outgoing": true }),
                    ),
                );
                script.emit_update(update);
                wait_for_dirty_chat(&gateway, 1101).await;

                let refreshed = gateway.chats().await.unwrap();
                assert_eq!(refreshed.len(), 1, "{label}");
                assert_eq!(refreshed[0].id, 1101, "{label}");
                assert_eq!(refreshed[0].title, title, "{label}");
                assert!(
                    gateway.dirty_chat_summaries.lock().await.is_empty(),
                    "{label} left a stale dirty marker"
                );
            }

            let targeted = script
                .traces()
                .into_iter()
                .filter(|trace| trace.kind == "getChat" && trace.chat_id == Some(1101))
                .count();
            assert_eq!(targeted, 10);
            script.assert_drained();
        });
    }

    #[test]
    fn scripted_tdjson_characterizes_search_routes_pagination_dedup_and_filters() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            gateway
                .chat_kinds
                .write()
                .await
                .extend([(1101, ChatKind::Direct), (1102, ChatKind::Secret)]);

            let global_a = raw_text_message(1101, 7001, 1_700_000_001, true, false, 42, "Global A");
            let global_b = raw_text_message(1101, 7002, 1_700_000_002, true, false, 42, "Global B");
            let global_c = raw_text_message(1101, 7003, 1_700_000_003, true, false, 42, "Global C");
            script.respond(
                json!({
                    "@type": "searchMessages",
                    "chat_list": null,
                    "query": "synthetic query",
                    "offset": "",
                    "limit": 100,
                    "filter": null,
                    "chat_type_filter": null,
                    "min_date": 0,
                    "max_date": 0
                }),
                json!({
                    "@type": "foundMessages",
                    "messages": [global_a, global_b.clone()],
                    "next_offset": "page-2"
                }),
            );
            script.respond(
                json!({
                    "@type": "searchMessages",
                    "chat_list": null,
                    "query": "synthetic query",
                    "offset": "page-2",
                    "limit": 100,
                    "filter": null,
                    "chat_type_filter": null,
                    "min_date": 0,
                    "max_date": 0
                }),
                json!({
                    "@type": "foundMessages",
                    "messages": [global_b, global_c],
                    "next_offset": ""
                }),
            );
            script.respond(
                json!({
                    "@type": "searchSecretMessages",
                    "chat_id": 0,
                    "query": "synthetic query",
                    "offset": "",
                    "limit": 100,
                    "filter": null
                }),
                json!({ "@type": "foundMessages", "messages": [], "next_offset": "" }),
            );
            for message_id in 7001..=7003 {
                respond_with_reach(&script, 1101, message_id, DeletionReach::Everyone);
            }
            let global = gateway
                .search(&search_request("synthetic query"))
                .await
                .unwrap();
            assert_eq!(
                global
                    .iter()
                    .map(|message| message.message_id)
                    .collect::<Vec<_>>(),
                [7003, 7002, 7001]
            );

            let scoped_a = raw_text_message(1101, 7011, 1_700_000_011, true, false, 42, "Scoped A");
            let scoped_b = raw_text_message(1101, 7012, 1_700_000_012, true, false, 42, "Scoped B");
            let secret = raw_text_message(1102, 7013, 1_700_000_013, true, false, 42, "Secret");
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "scope",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [scoped_a, scoped_b.clone()],
                    "next_from_message_id": 7012
                }),
            );
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "scope",
                    "sender_id": null,
                    "from_message_id": 7012,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [scoped_b],
                    "next_from_message_id": 0
                }),
            );
            script.respond(
                json!({
                    "@type": "searchSecretMessages",
                    "chat_id": 1102,
                    "query": "scope",
                    "offset": "",
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundMessages",
                    "messages": [secret],
                    "next_offset": ""
                }),
            );
            for (chat_id, message_id) in [(1101, 7011), (1101, 7012), (1102, 7013)] {
                respond_with_reach(&script, chat_id, message_id, DeletionReach::Everyone);
            }
            let mut scoped_request = search_request("scope");
            scoped_request.chat_ids = vec![1101, 1102];
            let scoped = gateway.search(&scoped_request).await.unwrap();
            assert_eq!(scoped.len(), 3);
            assert_eq!(
                scoped
                    .iter()
                    .map(|message| message.message_id)
                    .collect::<HashSet<_>>(),
                HashSet::from([7011, 7012, 7013])
            );

            let trace_count = script.traces().len();
            assert!(
                gateway
                    .search(&search_request(""))
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(script.traces().len(), trace_count);
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1102,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [],
                    "next_from_message_id": 0
                }),
            );
            let mut scoped_empty = search_request("");
            scoped_empty.chat_ids = vec![1102];
            assert!(gateway.search(&scoped_empty).await.unwrap().is_empty());

            let filter_messages = [
                json!({
                    "@type": "message",
                    "id": 7021,
                    "chat_id": 1101,
                    "date": 1_700_000_021_i64,
                    "is_outgoing": true,
                    "is_pinned": false,
                    "sender_id": { "@type": "messageSenderUser", "user_id": 42 },
                    "content": { "@type": "messagePhoto", "caption": { "text": "Visible photo" } }
                }),
                json!({
                    "@type": "message",
                    "id": 7022,
                    "chat_id": 1101,
                    "date": 1_700_000_022_i64,
                    "is_outgoing": true,
                    "is_pinned": true,
                    "sender_id": { "@type": "messageSenderUser", "user_id": 42 },
                    "content": { "@type": "messagePhoto", "caption": { "text": "Pinned photo" } }
                }),
                json!({
                    "@type": "message",
                    "id": 7023,
                    "chat_id": 1101,
                    "date": 1_700_000_023_i64,
                    "is_outgoing": false,
                    "is_pinned": false,
                    "sender_id": { "@type": "messageSenderUser", "user_id": 42 },
                    "content": { "@type": "messagePhoto", "caption": { "text": "Incoming photo" } }
                }),
            ];
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "filter",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": { "@type": "searchMessagesFilterPhoto" }
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": filter_messages,
                    "next_from_message_id": 0
                }),
            );
            respond_with_reach(&script, 1101, 7021, DeletionReach::Everyone);
            let mut filtered = search_request("filter");
            filtered.chat_ids = vec![1101];
            filtered.chat_kinds = vec![ChatKind::Direct];
            filtered.content_kinds = vec![ContentKind::Photo];
            filtered.direction = MessageDirection::Mine;
            filtered.min_date = DateTime::from_timestamp(1_700_000_020, 0);
            filtered.max_date = DateTime::from_timestamp(1_700_000_030, 0);
            filtered.exclude_pinned = true;
            assert_eq!(
                gateway
                    .search(&filtered)
                    .await
                    .unwrap()
                    .iter()
                    .map(|message| message.message_id)
                    .collect::<Vec<_>>(),
                [7021]
            );

            let privacy_message = raw_text_message(
                1101,
                7031,
                1_700_000_031,
                false,
                false,
                4401,
                "Synthetic contact person@example.invalid",
            );
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [privacy_message],
                    "next_from_message_id": 7031
                }),
            );
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 7031,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [],
                    "next_from_message_id": 0
                }),
            );
            script.respond(
                json!({ "@type": "getUser", "user_id": 4401 }),
                json!({
                    "@type": "user",
                    "id": 4401,
                    "first_name": "Synthetic",
                    "last_name": "Sender"
                }),
            );
            respond_with_reach(&script, 1101, 7031, DeletionReach::Everyone);
            let mut privacy = search_request("Synthetic Sender");
            privacy.chat_ids = vec![1101];
            privacy.direction = MessageDirection::Others;
            privacy.privacy_scan = true;
            let matches = gateway.search(&privacy).await.unwrap();
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].message_id, 7031);
            assert_eq!(matches[0].sender_name, "Synthetic Sender");
            assert!(
                matches[0]
                    .privacy_findings
                    .contains(&cleaner_domain::SensitiveDataKind::EmailAddress)
            );

            let traces = script.traces();
            assert_eq!(
                traces
                    .iter()
                    .filter(|trace| trace.kind == "searchMessages")
                    .count(),
                2
            );
            assert_eq!(
                traces
                    .iter()
                    .filter(|trace| trace.kind == "searchSecretMessages")
                    .count(),
                2
            );
            script.assert_drained();
        });
    }

    fn focused_search_page(query: &str) -> Value {
        json!({
            "@type": "searchChatMessages", "chat_id": 1101, "topic_id": null,
            "query": query, "sender_id": null, "from_message_id": 0,
            "offset": 0, "limit": 100, "filter": null
        })
    }

    fn focused_properties(message_id: i64) -> Value {
        json!({ "@type": "getMessageProperties", "chat_id": 1101, "message_id": message_id })
    }

    fn focused_reach() -> Value {
        json!({ "@type": "messageProperties", "can_be_deleted_for_all_users": true,
            "can_be_deleted_only_for_self": false })
    }

    fn assert_search_is_read_only(script: &ScriptedTdJson) {
        assert!(script.traces().iter().all(|trace| matches!(
            trace.kind.as_str(),
            "searchChatMessages"
                | "searchMessages"
                | "searchSecretMessages"
                | "getMessageProperties"
                | "getUser"
        )));
    }

    fn assert_search_superseded(result: Result<Vec<MessageSnapshot>, AppError>) {
        assert!(
            matches!(result, Err(AppError::Gateway(ref code)) if code == "TDLIB_SEARCH_SUPERSEDED"),
            "expected cancellation, got {result:?}"
        );
    }

    #[test]
    fn focused_privacy_refinement_matches_complete_extracted_content() {
        tauri::async_runtime::block_on(async {
            let cases = [
                (
                    "hiddenlong",
                    json!({ "@type": "messageText", "text": {
                    "text": format!("{} hiddenlong person@example.invalid", "x".repeat(350)) } }),
                ),
                (
                    "hiddenfile",
                    json!({ "@type": "messageDocument",
                    "caption": { "text": "person@example.invalid" },
                    "document": { "file_name": "hiddenfile.txt" } }),
                ),
                (
                    "+442079460958",
                    json!({ "@type": "messageContact", "contact": {
                    "first_name": "Synthetic", "last_name": "Contact", "phone_number": "+442079460958" } }),
                ),
                (
                    "hiddenvenue",
                    json!({ "@type": "messageVenue", "venue": {
                    "title": "hiddenvenue", "address": "person@example.invalid",
                    "location": { "latitude": 40.4168, "longitude": -3.7038 } } }),
                ),
            ];
            let mut observed = Vec::new();
            for (query, content) in cases {
                let (gateway, script, _directory) = scripted_gateway();
                let mut raw = raw_text_message(1101, 8101, 1_700_000_001, true, false, 42, "");
                raw["content"] = content;
                script.respond(
                    focused_search_page(""),
                    json!({ "messages": [raw], "next_from_message_id": 0 }),
                );
                respond_with_reach(&script, 1101, 8101, DeletionReach::Everyone);
                let mut request = search_request(query);
                request.chat_ids = vec![1101];
                request.privacy_scan = true;
                let matches = gateway.search(&request).await.unwrap();
                observed.push((
                    query,
                    matches
                        .iter()
                        .map(|message| message.message_id)
                        .collect::<Vec<_>>(),
                ));
                for message in &matches {
                    assert!(!message.privacy_findings.is_empty());
                    assert!(message.preview.chars().count() <= 300);
                }
                assert_search_is_read_only(&script);
                script.assert_drained();
            }
            assert_eq!(
                observed,
                [
                    ("hiddenlong", vec![8101]),
                    ("hiddenfile", vec![8101]),
                    ("+442079460958", vec![8101]),
                    ("hiddenvenue", vec![8101])
                ]
            );
        });
    }

    #[test]
    fn focused_ordinary_filters_reject_raw_messages_before_hydration() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            gateway
                .chat_kinds
                .write()
                .await
                .extend([(1101, ChatKind::Direct), (1102, ChatKind::BasicGroup)]);
            let mut wrong_content =
                raw_text_message(1101, 8205, 1_700_000_020, true, false, 42, "wrong content");
            wrong_content["content"] = json!({ "@type": "messagePhoto" });
            script.respond(
                focused_search_page("query"),
                json!({ "messages": [
                raw_text_message(1101, 8201, 1_700_000_020, false, false, 42, "incoming"),
                raw_text_message(1101, 8202, 1_700_000_020, true, true, 42, "pinned"),
                raw_text_message(1101, 8203, 1_700_000_001, true, false, 42, "too old"),
                raw_text_message(1101, 8204, 1_700_000_040, true, false, 42, "too new"),
                wrong_content,
                raw_text_message(1102, 8206, 1_700_000_020, true, false, 42, "wrong chat kind"),
                raw_text_message(1101, 8207, 1_700_000_020, true, false, 42, "accepted")
            ], "next_from_message_id": 0 }),
            );
            respond_with_reach(&script, 1101, 8207, DeletionReach::Everyone);
            let mut request = search_request("query");
            request.chat_ids = vec![1101];
            request.chat_kinds = vec![ChatKind::Direct];
            request.content_kinds = vec![ContentKind::Text];
            request.direction = MessageDirection::Mine;
            request.exclude_pinned = true;
            request.min_date = DateTime::from_timestamp(1_700_000_010, 0);
            request.max_date = DateTime::from_timestamp(1_700_000_030, 0);
            let matches = gateway.search(&request).await.unwrap();
            assert_eq!(
                matches
                    .iter()
                    .map(|message| message.message_id)
                    .collect::<Vec<_>>(),
                [8207]
            );
            assert_eq!(
                script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == "getMessageProperties")
                    .count(),
                1
            );
            assert_eq!(
                script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == "getUser")
                    .count(),
                0
            );
            assert_search_is_read_only(&script);
            script.assert_drained();
        });
    }

    async fn focused_hydration_bounded_case(privacy_scan: bool) {
        let (gateway, script, _directory) = scripted_gateway();
        let messages = (8301..=8325)
            .map(|id| {
                raw_text_message(
                    1101,
                    id,
                    1_700_000_000 + id,
                    true,
                    false,
                    42,
                    "person@example.invalid",
                )
            })
            .collect::<Vec<_>>();
        script.respond(
            focused_search_page(""),
            json!({ "messages": messages, "next_from_message_id": 0 }),
        );
        let mut pending = (8301..=8325)
            .map(|id| script.delay_response(focused_properties(id)))
            .collect::<Vec<_>>();
        let mut request = search_request("");
        request.chat_ids = vec![1101];
        request.privacy_scan = privacy_scan;
        request.limit = 25;
        let search = {
            let gateway = Arc::clone(&gateway);
            tokio::spawn(async move { gateway.search(&request).await })
        };
        wait_for_request_count(&script, "getMessageProperties", 12).await;
        assert_eq!(
            script
                .traces()
                .iter()
                .filter(|trace| trace.kind == "getMessageProperties")
                .count(),
            12
        );
        for response in pending.drain(..12) {
            response.respond(focused_reach());
        }
        wait_for_request_count(&script, "getMessageProperties", 24).await;
        assert_eq!(
            script
                .traces()
                .iter()
                .filter(|trace| trace.kind == "getMessageProperties")
                .count(),
            24
        );
        for response in pending.drain(..12) {
            response.respond(focused_reach());
        }
        wait_for_request_count(&script, "getMessageProperties", 25).await;
        pending.pop().unwrap().respond(focused_reach());
        let matches = search.await.unwrap().unwrap();
        assert_eq!(matches.len(), 25);
        assert_eq!(matches.first().unwrap().message_id, 8325);
        assert_eq!(matches.last().unwrap().message_id, 8301);
        assert_search_is_read_only(&script);
        script.assert_drained();
    }

    #[test]
    fn focused_ordinary_hydration_is_concurrent_and_bounded() {
        tauri::async_runtime::block_on(focused_hydration_bounded_case(false));
    }

    #[test]
    fn terminal_candidate_page_at_the_budget_is_complete() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            let messages: Vec<_> = (1..=100)
                .map(|id| raw_text_message(1101, id, 1_700_000_000 + id, true, true, 42, "match"))
                .collect();
            script.respond(
                focused_search_page(""),
                json!({"messages": messages, "next_from_message_id": 0}),
            );
            let mut request = search_request("");
            request.chat_ids = vec![1101];
            request.exclude_pinned = true;
            let page = gateway.search_result(&request).await.unwrap();
            assert!(page.items.is_empty());
            assert_eq!(page.completion, SearchCompletion::Complete);
            script.assert_drained();
        });
    }

    #[test]
    fn newest_secret_match_is_included_before_limiting_hydration() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            gateway
                .chat_kinds
                .write()
                .await
                .extend([(1101, ChatKind::Direct), (1102, ChatKind::Secret)]);
            let older = raw_text_message(1101, 1, 1_700_000_001, true, false, 42, "match");
            let newer = raw_text_message(1102, 2, 1_700_000_002, true, false, 42, "match");
            script.respond(json!({"@type":"searchMessages","chat_list":null,"query":"match","offset":"","limit":100,"filter":null,"chat_type_filter":null,"min_date":0,"max_date":0}),
                json!({"messages":[older],"next_offset":""}));
            script.respond(json!({"@type":"searchSecretMessages","chat_id":0,"query":"match","offset":"","limit":100,"filter":null}),
                json!({"messages":[newer],"next_offset":""}));
            respond_with_reach(&script, 1102, 2, DeletionReach::Everyone);
            let mut request = search_request("match");
            request.limit = 1;
            let page = gateway.search_result(&request).await.unwrap();
            assert_eq!(page.items[0].message_id, 2);
            assert_eq!(page.completion, SearchCompletion::ResultLimit);
            script.assert_drained();
        });
    }

    #[test]
    fn focused_candidate_cap_retains_matches_below_limit() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            for page in 0..10 {
                let messages = (page * 100 + 1..=page * 100 + 100)
                    .map(|id| {
                        raw_text_message(1101, id, 1_700_000_000 + id, true, id > 499, 42, "match")
                    })
                    .collect::<Vec<_>>();
                let mut native = focused_search_page("");
                native["from_message_id"] = json!(page * 100);
                script.respond(
                    native,
                    json!({"messages": messages, "next_from_message_id": (page + 1) * 100}),
                );
            }
            for id in 1..=499 {
                script.respond(focused_properties(id), focused_reach());
            }
            let mut request = search_request("");
            request.chat_ids = vec![1101];
            request.limit = 500;
            request.exclude_pinned = true;
            let result = gateway.search_result(&request).await.unwrap();
            assert_eq!(result.items.len(), 499);
            assert_eq!(
                serde_json::to_value(result.completion).unwrap(),
                "candidate_limit"
            );
            assert!(result.next_cursor.is_none());
            assert_search_is_read_only(&script);
            script.assert_drained();
        });
    }

    #[test]
    fn privacy_scan_reports_only_actual_overflow_even_after_intermediate_trimming() {
        tauri::async_runtime::block_on(async {
            for (count, missing_chat, expected) in [
                (1, false, SearchCompletion::Complete),
                (2, false, SearchCompletion::ResultLimit),
                (3, false, SearchCompletion::ResultLimit),
                (3, true, SearchCompletion::Incomplete),
            ] {
                let (gateway, script, _directory) = scripted_gateway();
                if missing_chat {
                    let mut first = focused_search_page("");
                    first["chat_id"] = json!(1100);
                    script.respond(
                        first,
                        json!({"@type":"error","code":404,"message":"UNAVAILABLE"}),
                    );
                }
                let messages: Vec<_> = (1..=count)
                    .map(|id| {
                        raw_text_message(
                            1101,
                            id,
                            1_700_000_000 + id,
                            true,
                            false,
                            42,
                            "person@example.invalid",
                        )
                    })
                    .collect();
                script.respond(
                    focused_search_page(""),
                    json!({"messages": messages, "next_from_message_id": 0}),
                );
                for id in 1..=count {
                    script.respond(focused_properties(id), focused_reach());
                }
                let mut request = search_request("");
                request.chat_ids = if missing_chat {
                    vec![1100, 1101]
                } else {
                    vec![1101]
                };
                request.privacy_scan = true;
                request.limit = 1;
                let page = gateway.search_result(&request).await.unwrap();
                assert_eq!(page.completion, expected, "match count {count}");
                assert_eq!(page.items.len(), 1);
                assert_eq!(page.items[0].message_id, count);
                script.assert_drained();
            }
        });
    }

    #[test]
    fn focused_stalled_or_unavailable_privacy_search_never_claims_complete() {
        tauri::async_runtime::block_on(async {
            let mut unexpected = Vec::new();
            for (privacy, missing, with_match) in [
                (false, false, true),
                (true, false, true),
                (true, true, true),
                (true, true, false),
            ] {
                let (gateway, script, _directory) = scripted_gateway();
                let messages = if with_match {
                    vec![raw_text_message(
                        1101,
                        9101,
                        1_700_000_001,
                        true,
                        false,
                        42,
                        "person@example.invalid",
                    )]
                } else {
                    vec![]
                };
                script.respond(
                    focused_search_page(""),
                    json!({"messages": messages,"next_from_message_id":if missing {0} else {99}}),
                );
                let mut next = focused_search_page("");
                if missing {
                    next["chat_id"] = json!(1102);
                    script.respond(
                        next,
                        json!({"@type":"error","code":404,"message":"SYNTHETIC_UNAVAILABLE"}),
                    );
                } else {
                    next["from_message_id"] = json!(99);
                    script.respond(next, json!({"messages":[],"next_from_message_id":99}));
                }
                if with_match {
                    script.respond(focused_properties(9101), focused_reach());
                }
                let mut request = search_request("");
                request.chat_ids = if missing {
                    vec![1101, 1102]
                } else {
                    vec![1101]
                };
                request.privacy_scan = privacy;
                let result = gateway.search_result(&request).await.unwrap();
                assert_eq!(
                    result.items.len(),
                    usize::from(with_match),
                    "retain other valid matches"
                );
                if serde_json::to_value(result.completion).unwrap() != "incomplete" {
                    unexpected.push((privacy, missing, with_match));
                }
                assert!(result.next_cursor.is_none());
                assert_search_is_read_only(&script);
                script.assert_drained();
            }
            assert!(
                unexpected.is_empty(),
                "incomplete searches presented as complete or wrong limit: {unexpected:?}"
            );
        });
    }

    #[test]
    fn focused_privacy_hydration_is_concurrent_and_bounded() {
        tauri::async_runtime::block_on(focused_hydration_bounded_case(true));
    }

    async fn focused_superseding_pagination_case(route: &str) {
        let (gateway, script, _directory) = scripted_gateway();
        let mut request = search_request("query");
        let first = match route {
            "searchMessages" => json!({ "@type": route, "chat_list": null, "query": "query",
                        "offset": "", "limit": 100, "filter": null, "chat_type_filter": null, "min_date": 0, "max_date": 0 }),
            "searchSecretMessages" => {
                request.chat_ids = vec![1101];
                gateway
                    .chat_kinds
                    .write()
                    .await
                    .insert(1101, ChatKind::Secret);
                json!({ "@type": route, "chat_id": 1101, "query": "query", "offset": "", "limit": 100, "filter": null })
            }
            _ => {
                request.chat_ids = vec![1101];
                if route == "privacy" {
                    request.privacy_scan = true;
                    request.query.clear();
                }
                focused_search_page(&request.query)
            }
        };
        let pending = script.delay_response(first);
        let search = {
            let gateway = Arc::clone(&gateway);
            tokio::spawn(async move { gateway.search(&request).await })
        };
        wait_for_request_count(
            &script,
            if route == "privacy" {
                "searchChatMessages"
            } else {
                route
            },
            1,
        )
        .await;
        assert!(
            gateway
                .search(&search_request(""))
                .await
                .unwrap()
                .is_empty()
        );
        let stale = tokio::time::timeout(std::time::Duration::from_secs(1), search)
            .await
            .expect("superseded read must wake before native response")
            .unwrap();
        assert_search_superseded(stale);
        pending.assert_cancelled();
        assert_eq!(
            script.traces().len(),
            1,
            "superseded {route} issued more work"
        );
        assert_search_is_read_only(&script);
        script.assert_drained();
    }

    #[test]
    fn focused_superseding_search_stops_global_pagination() {
        tauri::async_runtime::block_on(focused_superseding_pagination_case("searchMessages"));
    }

    #[test]
    fn focused_superseding_search_stops_chat_pagination() {
        tauri::async_runtime::block_on(focused_superseding_pagination_case("searchChatMessages"));
    }

    #[test]
    fn focused_superseding_search_stops_secret_pagination() {
        tauri::async_runtime::block_on(focused_superseding_pagination_case("searchSecretMessages"));
    }

    #[test]
    fn focused_superseding_search_wakes_blocked_privacy_page() {
        tauri::async_runtime::block_on(focused_superseding_pagination_case("privacy"));
    }

    async fn focused_superseding_hydration_case(privacy_scan: bool) {
        let (gateway, script, _directory) = scripted_gateway();
        let messages = (8401..=8425)
            .map(|id| {
                raw_text_message(
                    1101,
                    id,
                    1_700_000_000 + id,
                    true,
                    false,
                    42,
                    "person@example.invalid",
                )
            })
            .collect::<Vec<_>>();
        script.respond(
            focused_search_page(""),
            json!({ "messages": messages, "next_from_message_id": 0 }),
        );
        let mut pending = (8401..=8412)
            .map(|id| script.delay_response(focused_properties(id)))
            .collect::<Vec<_>>();
        let mut request = search_request("");
        request.chat_ids = vec![1101];
        request.privacy_scan = privacy_scan;
        request.limit = 25;
        let search = {
            let gateway = Arc::clone(&gateway);
            tokio::spawn(async move { gateway.search(&request).await })
        };
        // Block the complete first batch before superseding so every request
        // that passed its generation check has already recorded its trace.
        wait_for_request_count(&script, "getMessageProperties", 12).await;
        assert!(
            gateway
                .search(&search_request(""))
                .await
                .unwrap()
                .is_empty()
        );
        let started = script
            .traces()
            .iter()
            .filter(|trace| trace.kind == "getMessageProperties")
            .count();
        assert_eq!(started, 12);
        assert_search_superseded(
            tokio::time::timeout(std::time::Duration::from_secs(1), search)
                .await
                .expect("cancel hydration before replies")
                .unwrap(),
        );
        for response in pending.drain(..) {
            response.assert_cancelled();
        }
        assert_eq!(
            script
                .traces()
                .iter()
                .filter(|trace| trace.kind == "getMessageProperties")
                .count(),
            started
        );
        assert_search_is_read_only(&script);
    }

    #[test]
    fn focused_superseding_search_stops_ordinary_hydration() {
        tauri::async_runtime::block_on(focused_superseding_hydration_case(false));
    }

    #[test]
    fn focused_superseding_search_stops_privacy_hydration() {
        tauri::async_runtime::block_on(focused_superseding_hydration_case(true));
    }

    #[test]
    fn focused_superseding_sender_lookup_prevents_property_hydration() {
        tauri::async_runtime::block_on(async {
            for privacy_scan in [false, true] {
                let (gateway, script, _directory) = scripted_gateway();
                script.respond(focused_search_page(""), json!({ "messages": [
                    raw_text_message(1101, 8501, 1_700_000_001, false, false, 45, "person@example.invalid")
                ], "next_from_message_id": 0 }));
                let pending = script.delay_response(json!({ "@type": "getUser", "user_id": 45 }));
                let mut request = search_request("");
                request.chat_ids = vec![1101];
                request.privacy_scan = privacy_scan;
                let search = {
                    let gateway = Arc::clone(&gateway);
                    tokio::spawn(async move { gateway.search(&request).await })
                };
                wait_for_request_count(&script, "getUser", 1).await;
                assert!(
                    gateway
                        .search(&search_request(""))
                        .await
                        .unwrap()
                        .is_empty()
                );
                assert_search_superseded(
                    tokio::time::timeout(std::time::Duration::from_secs(1), search)
                        .await
                        .expect("cancel sender read before reply")
                        .unwrap(),
                );
                pending.assert_cancelled();
                assert_eq!(
                    script
                        .traces()
                        .iter()
                        .filter(|trace| trace.kind == "getMessageProperties")
                        .count(),
                    0
                );
                assert_search_is_read_only(&script);
                script.assert_drained();
            }
        });
    }

    #[test]
    fn privacy_search_handles_unicode_iban_candidates() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            gateway
                .chat_kinds
                .write()
                .await
                .insert(1101, ChatKind::Direct);
            script.respond(
                json!({
                    "@type": "searchChatMessages", "chat_id": 1101, "topic_id": null,
                    "query": "", "sender_id": null, "from_message_id": 0,
                    "offset": 0, "limit": 100, "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [raw_text_message(
                        1101, 7031, 1_700_000_031, false, false, 4401,
                        "GB\u{0967}\u{0968}AAAAAAAAAAA \u{212a}\u{212a}12AAAAAAAAAAA alice@example.invalid"
                    )],
                    "next_from_message_id": 0
                }),
            );
            script.respond(
                json!({ "@type": "getUser", "user_id": 4401 }),
                json!({ "@type": "user", "id": 4401, "first_name": "Synthetic", "last_name": "Sender" }),
            );
            respond_with_reach(&script, 1101, 7031, DeletionReach::Everyone);
            let mut request = search_request("");
            request.chat_ids = vec![1101];
            request.privacy_scan = true;
            let matches = gateway.search(&request).await.unwrap();
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].message_id, 7031);
            assert_eq!(
                matches[0].privacy_findings,
                vec![cleaner_domain::SensitiveDataKind::EmailAddress]
            );
            script.assert_drained();
        });
    }

    #[test]
    fn privacy_search_follows_a_cursor_after_tdlib_omits_an_invalid_preview_page() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            gateway
                .chat_kinds
                .write()
                .await
                .insert(1101, ChatKind::Direct);

            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "total_count": 19,
                    "messages": [],
                    "next_from_message_id": 7030
                }),
            );

            let mut privacy_message = raw_text_message(
                1101,
                7031,
                1_700_000_031,
                false,
                false,
                4401,
                "Synthetic contact person@example.invalid",
            );
            privacy_message["content"]["link_preview"] = json!({
                "@type": "linkPreview",
                "url": "https://example.invalid/private?token=synthetic",
                "type": { "@type": "linkPreviewTypeUnsupported" }
            });
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 7030,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "total_count": 0,
                    "messages": [privacy_message.clone()],
                    "next_from_message_id": 7020
                }),
            );
            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "",
                    "sender_id": null,
                    "from_message_id": 7020,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "total_count": 0,
                    "messages": [privacy_message],
                    "next_from_message_id": 0
                }),
            );
            script.respond(
                json!({ "@type": "getUser", "user_id": 4401 }),
                json!({
                    "@type": "user",
                    "id": 4401,
                    "first_name": "Synthetic",
                    "last_name": "Sender"
                }),
            );
            respond_with_reach(&script, 1101, 7031, DeletionReach::Everyone);

            let mut request = search_request("");
            request.chat_ids = vec![1101];
            request.privacy_scan = true;
            let matches = gateway.search(&request).await.unwrap();

            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].message_id, 7031);
            assert!(
                matches[0]
                    .privacy_findings
                    .contains(&cleaner_domain::SensitiveDataKind::EmailAddress)
            );
            assert_eq!(
                script
                    .traces()
                    .iter()
                    .filter(|trace| trace.kind == "searchChatMessages")
                    .count(),
                3
            );
            script.assert_drained();
        });
    }

    #[test]
    fn chat_cleanup_stops_when_tdlib_repeats_an_earlier_cursor() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            for (from_message_id, next_from_message_id) in [(0, 7010), (7010, 7020), (7020, 7010)] {
                script.respond(
                    json!({
                        "@type": "searchChatMessages",
                        "chat_id": 1101,
                        "topic_id": null,
                        "query": "",
                        "sender_id": null,
                        "from_message_id": from_message_id,
                        "offset": 0,
                        "limit": 100,
                        "filter": null
                    }),
                    json!({
                        "@type": "foundChatMessages",
                        "total_count": 0,
                        "messages": [],
                        "next_from_message_id": next_from_message_id
                    }),
                );
            }

            assert!(gateway.raw_chat_messages(1101).await.unwrap().is_empty());
            script.assert_drained();
        });
    }

    #[test]
    fn every_tdlib_search_loop_has_a_finite_page_budget() {
        let mut page_count = 0;
        for _ in 0..TDLIB_SEARCH_MAX_PAGES {
            check_search_page_budget(&mut page_count).unwrap();
        }
        assert!(matches!(
            check_search_page_budget(&mut page_count),
            Err(AppError::Gateway(code)) if code == "TDLIB_SEARCH_PAGE_LIMIT"
        ));
    }

    #[test]
    fn scripted_tdjson_routes_every_supported_search_filter_and_multi_kind_null() {
        tauri::async_runtime::block_on(async {
            let (gateway, script, _directory) = scripted_gateway();
            gateway
                .chat_kinds
                .write()
                .await
                .insert(1101, ChatKind::Direct);

            let cases = [
                (ContentKind::Photo, "photo", "searchMessagesFilterPhoto"),
                (ContentKind::Video, "video", "searchMessagesFilterVideo"),
                (ContentKind::File, "file", "searchMessagesFilterDocument"),
                (ContentKind::Voice, "voice", "searchMessagesFilterVoiceNote"),
                (ContentKind::Audio, "audio", "searchMessagesFilterAudio"),
                (
                    ContentKind::Animation,
                    "animation",
                    "searchMessagesFilterAnimation",
                ),
            ];
            for (kind, label, filter) in cases {
                let query = format!("synthetic-filter-{label}");
                script.respond(
                    json!({
                        "@type": "searchChatMessages",
                        "chat_id": 1101,
                        "topic_id": null,
                        "query": query,
                        "sender_id": null,
                        "from_message_id": 0,
                        "offset": 0,
                        "limit": 100,
                        "filter": { "@type": filter }
                    }),
                    json!({
                        "@type": "foundChatMessages",
                        "messages": [],
                        "next_from_message_id": 0
                    }),
                );
                let mut request = search_request(&query);
                request.chat_ids = vec![1101];
                request.content_kinds = vec![kind];
                assert!(
                    gateway.search(&request).await.unwrap().is_empty(),
                    "{label}"
                );
            }

            script.respond(
                json!({
                    "@type": "searchChatMessages",
                    "chat_id": 1101,
                    "topic_id": null,
                    "query": "synthetic-filter-multiple",
                    "sender_id": null,
                    "from_message_id": 0,
                    "offset": 0,
                    "limit": 100,
                    "filter": null
                }),
                json!({
                    "@type": "foundChatMessages",
                    "messages": [],
                    "next_from_message_id": 0
                }),
            );
            let mut multiple = search_request("synthetic-filter-multiple");
            multiple.chat_ids = vec![1101];
            multiple.content_kinds = vec![ContentKind::Photo, ContentKind::Video];
            assert!(gateway.search(&multiple).await.unwrap().is_empty());

            assert_eq!(
                script
                    .traces()
                    .into_iter()
                    .filter(|trace| trace.kind == "searchChatMessages")
                    .count(),
                7
            );
            script.assert_drained();
        });
    }

    fn fixture(name: &str) -> Value {
        let raw = match name {
            "message-content" => {
                include_str!("../../../../tests/fixtures/tdlib/message-content.json")
            }
            "member-statuses" => {
                include_str!("../../../../tests/fixtures/tdlib/member-statuses.json")
            }
            "chat-positions" => {
                include_str!("../../../../tests/fixtures/tdlib/chat-positions.json")
            }
            "live-orchestration" => {
                include_str!("../../../../tests/fixtures/tdlib/live-orchestration.json")
            }
            _ => panic!("unknown synthetic TDLib fixture"),
        };
        serde_json::from_str(raw).expect("valid synthetic TDLib fixture")
    }

    #[test]
    fn normalizes_every_supported_message_content_fixture() {
        let cases = fixture("message-content");
        let cases = cases.as_array().expect("message content fixture array");
        assert_eq!(cases.len(), 13);

        let mut actual_kinds = cases
            .iter()
            .map(|case| case["expectedKind"].as_str().unwrap())
            .collect::<Vec<_>>();
        actual_kinds.sort_unstable();
        assert_eq!(
            actual_kinds,
            [
                "animation",
                "audio",
                "contact",
                "file",
                "location",
                "other",
                "photo",
                "poll",
                "service",
                "sticker",
                "text",
                "video",
                "voice",
            ]
        );

        for case in cases {
            let (kind, preview) = content_preview(&case["content"]);
            assert_eq!(
                serde_json::to_value(kind).unwrap(),
                case["expectedKind"],
                "{}",
                case["name"]
            );
            assert_eq!(
                preview,
                case["expectedPreview"].as_str().unwrap(),
                "{}",
                case["name"]
            );
            assert_eq!(
                sensitive_content_text(&case["content"]),
                case["expectedSensitiveText"].as_str().unwrap(),
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn normalizes_every_member_status_fixture() {
        let cases = fixture("member-statuses");
        let cases = cases.as_array().expect("member status fixture array");
        assert_eq!(cases.len(), 8);

        let mut actual_names = cases
            .iter()
            .map(|case| case["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        actual_names.sort_unstable();
        assert_eq!(
            actual_names,
            [
                "administrator-with-delete",
                "administrator-without-delete",
                "banned",
                "creator",
                "left",
                "member",
                "restricted-member",
                "restricted-nonmember",
            ]
        );

        for case in cases {
            let (role, can_delete, can_leave) = role_from_status(Some(&case["status"]));
            assert_eq!(
                serde_json::to_value(role).unwrap(),
                case["expectedRole"],
                "{}",
                case["name"]
            );
            assert_eq!(
                can_delete,
                case["expectedDelete"].as_bool().unwrap(),
                "{}",
                case["name"]
            );
            assert_eq!(
                can_leave,
                case["expectedLeave"].as_bool().unwrap(),
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn normalizes_every_chat_position_fixture() {
        let cases = fixture("chat-positions");
        let cases = cases.as_array().expect("chat position fixture array");
        assert_eq!(cases.len(), 4);

        let mut actual_names = cases
            .iter()
            .map(|case| case["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        actual_names.sort_unstable();
        assert_eq!(
            actual_names,
            [
                "unrelated-list",
                "visible-archive",
                "visible-main",
                "zero-order-main",
            ]
        );

        for case in cases {
            assert!(
                case["positions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|position| position["order"].is_string()),
                "{}",
                case["name"]
            );
            let chat = json!({ "positions": case["positions"].clone() });
            assert_eq!(
                chat_is_in_catalog(&chat),
                case["expectedInCatalog"].as_bool().unwrap(),
                "{}",
                case["name"]
            );
        }
    }

    #[test]
    fn distinguishes_user_and_chat_message_senders() {
        let user_sender = json!({
            "@type": "messageSenderUser",
            "user_id": 123
        });
        assert!(user_sender["user_id"].is_number());
        assert_eq!(message_sender_id(&user_sender), (123, false));
        assert_eq!(
            message_sender_id(&json!({
                "@type": "messageSenderChat",
                "chat_id": 456
            })),
            (456, true)
        );
    }

    #[test]
    fn maps_only_a_single_supported_media_kind_to_a_tdlib_filter() {
        assert_eq!(
            search_filter(&[ContentKind::File]),
            json!({ "@type": "searchMessagesFilterDocument" })
        );
        assert_eq!(
            search_filter(&[ContentKind::Photo, ContentKind::Video]),
            Value::Null
        );
    }

    #[test]
    fn caps_message_preview_at_300_characters() {
        let (kind, preview) = content_preview(&json!({
            "@type": "messageText",
            "text": { "text": "x".repeat(301) }
        }));
        assert_eq!(kind, ContentKind::Text);
        assert_eq!(preview, "x".repeat(300));
        assert_eq!(preview.chars().count(), 300);
    }

    #[test]
    fn maps_text_caption_and_admin_rights() {
        let (kind, preview) = content_preview(&json!({
            "@type": "messagePhoto",
            "caption": { "@type": "formattedText", "text": "Sensitive caption", "entities": [] }
        }));
        assert_eq!(kind, ContentKind::Photo);
        assert_eq!(preview, "Sensitive caption");
        assert_eq!(
            role_from_status(Some(&json!({
                "@type": "chatMemberStatusAdministrator",
                "rights": { "can_delete_messages": true }
            }))),
            (ChatRole::AdminWithDelete, true, true)
        );
    }

    #[test]
    fn parses_int53_and_int64_json_forms() {
        assert_eq!(value_i64(Some(&json!(42))), Some(42));
        assert_eq!(value_i64(Some(&json!("922337"))), Some(922_337));
    }

    #[test]
    fn recognizes_only_visible_main_or_archive_chat_positions() {
        assert!(chat_is_in_catalog(&json!({
            "positions": [{ "list": { "@type": "chatListMain" }, "order": "123" }]
        })));
        assert!(chat_is_in_catalog(&json!({
            "positions": [{ "list": { "@type": "chatListArchive" }, "order": 456 }]
        })));
        assert!(!chat_is_in_catalog(&json!({
            "positions": [{ "list": { "@type": "chatListMain" }, "order": 0 }]
        })));
        assert!(!chat_is_in_catalog(&json!({ "positions": [] })));
    }

    #[test]
    fn refuses_empty_auth_values() {
        assert!(bounded_secret(" ", 1, 32, "code").is_err());
    }

    #[test]
    fn extracts_sensitive_contact_and_location_fields_without_serializing_tdlib_metadata() {
        let contact = json!({
            "@type": "messageContact",
            "contact": {
                "phone_number": "+1 202 555 0147",
                "first_name": "Alex",
                "last_name": "Rivera",
                "user_id": "999999999999"
            }
        });
        let text = sensitive_content_text(&contact);
        assert!(text.contains("+1 202 555 0147"));
        assert!(!text.contains("999999999999"));

        let location = json!({
            "@type": "messageLocation",
            "location": { "latitude": 19.4326, "longitude": -99.1332 }
        });
        assert_eq!(sensitive_content_text(&location), "19.4326, -99.1332");

        let long_text = format!("{} person@example.com", "x".repeat(350));
        let message = json!({
            "@type": "messageText",
            "text": { "@type": "formattedText", "text": long_text, "entities": [] }
        });
        let extracted = sensitive_content_text(&message);
        assert!(extracted.len() > 300);
        assert!(
            detect_sensitive_data(&extracted, ContentKind::Text)
                .contains(&cleaner_domain::SensitiveDataKind::EmailAddress)
        );
    }
}
