//! Core self-check and atomic binary update against `Wcoom/honk-android` GitHub Releases.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::Json;
use axum::extract::Request;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;
use url::Url;

use super::{
    ApiError, ErrorCode, NativeState, body, error, parse_query, timestamp, types::RequestId,
};
use crate::configuration::digest as sha256_hex;
use crate::download_route::{self, Detour, Failed, Outbounds};
use crate::marked_http::{self, Deadline, Reply};

pub(super) const GITHUB_REPO: &str = "Wcoom/honk-android";
const DEFAULT_API_LATEST_URL: &str =
    "https://api.github.com/repos/Wcoom/honk-android/releases/latest";
const DEFAULT_WEB_LATEST_URL: &str = "https://github.com/Wcoom/honk-android/releases/latest";
const DEFAULT_DOWNLOAD_BASE_URL: &str =
    "https://github.com/Wcoom/honk-android/releases/download";
const DEFAULT_ASSET_NAME: &str = "honk-android-arm64";
const CHECKSUM_FILE_NAME: &str = "SHA256SUMS.txt";

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const CHECKSUM_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_API_JSON_BYTES: usize = 512 * 1024;
const MAX_CHECKSUM_BYTES: usize = 64 * 1024;
const MAX_CORE_BINARY_BYTES: usize = 128 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const EM_AARCH64: u16 = 0x00b7;

#[derive(Clone, Debug)]
pub(crate) struct CoreUpdateConfig {
    pub(crate) repo: &'static str,
    pub(crate) api_latest_url: String,
    pub(crate) web_latest_url: String,
    pub(crate) download_base_url: String,
    pub(crate) asset_name: &'static str,
    pub(crate) expected_elf_machine: Option<u16>,
    pub(crate) verify_exec: bool,
    pub(crate) skip_restart: bool,
    pub(crate) target_path_override: Option<PathBuf>,
}

impl Default for CoreUpdateConfig {
    fn default() -> Self {
        Self {
            repo: GITHUB_REPO,
            api_latest_url: DEFAULT_API_LATEST_URL.to_owned(),
            web_latest_url: DEFAULT_WEB_LATEST_URL.to_owned(),
            download_base_url: DEFAULT_DOWNLOAD_BASE_URL.to_owned(),
            asset_name: DEFAULT_ASSET_NAME,
            expected_elf_machine: cfg!(target_arch = "aarch64").then_some(EM_AARCH64),
            verify_exec: true,
            skip_restart: false,
            target_path_override: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct CachedError {
    code: &'static str,
    message: String,
}

#[derive(Debug)]
struct ReleaseMetadata {
    source: &'static str,
    tag_name: String,
    release_url: Option<String>,
    published_at: Option<String>,
    notes: Option<String>,
    asset_url: String,
    checksum_url: String,
    asset_size: Option<u64>,
    api_digest: Option<String>,
    sums_sha256: Option<String>,
}

#[derive(Default)]
struct CachedCheck {
    checked_at: Option<SystemTime>,
    latest: Option<Arc<ReleaseMetadata>>,
    last_error: Option<CachedError>,
    installed_version: Option<String>,
}

impl CachedCheck {
    fn has_update(&self, tag: &str) -> bool {
        version_is_newer(self.installed_version.as_deref().unwrap_or(crate::VERSION), tag)
    }
}

pub(crate) struct CoreUpdateService {
    config: CoreUpdateConfig,
    cache: Mutex<CachedCheck>,
    check_lock: tokio::sync::Mutex<()>,
    apply_lock: Arc<tokio::sync::Semaphore>,
}

impl Default for CoreUpdateService {
    fn default() -> Self {
        Self::with_config(CoreUpdateConfig::default())
    }
}

impl CoreUpdateService {
    pub(crate) fn with_config(config: CoreUpdateConfig) -> Self {
        Self {
            config,
            cache: Mutex::new(CachedCheck::default()),
            check_lock: tokio::sync::Mutex::new(()),
            apply_lock: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }

    pub(super) fn capability(&self, admin_authorized: bool) -> Value {
        let (_, reason) = self.inspect_target(admin_authorized);
        json!({
            "available": true,
            "can_apply": reason.is_none(),
            "cannot_apply_reason": reason,
            "repo": self.config.repo,
            "asset": self.config.asset_name,
            "target": crate::TARGET,
        })
    }

    fn inspect_target(&self, admin_authorized: bool) -> (Option<PathBuf>, Option<&'static str>) {
        let exe = self
            .config
            .target_path_override
            .clone()
            .or_else(resolve_current_executable_path);
        let Some(exe_path) = exe else {
            return (None, Some("executable_unavailable"));
        };
        if !admin_authorized {
            return (Some(exe_path), Some("admin_authorization_required"));
        }
        if self.config.target_path_override.is_none() && !cfg!(target_arch = "aarch64") {
            return (Some(exe_path), Some("unsupported_target"));
        }
        let Some(parent) = exe_path.parent() else {
            return (Some(exe_path), Some("executable_dir_unavailable"));
        };
        use nix::unistd::{AccessFlags, access};
        if access(parent, AccessFlags::W_OK | AccessFlags::X_OK).is_err() {
            return (Some(exe_path), Some("executable_dir_read_only"));
        }
        (Some(exe_path), None)
    }

    fn status_json(&self, state: &NativeState) -> Value {
        let admin = state.observation.configuration.profile.can_write(&state.settings);
        let (exe_path, reason) = self.inspect_target(admin);
        let applying = self.apply_lock.available_permits() == 0;
        let cache = self.cache.lock();
        let latest = cache.latest.as_deref();
        let has_update = latest.is_some_and(|rel| cache.has_update(&rel.tag_name));
        json!({
            "observed_at": timestamp(SystemTime::now()),
            "repo": self.config.repo,
            "current_version": crate::VERSION,
            "current_revision": (!crate::REVISION.is_empty()).then_some(crate::REVISION),
            "target": crate::TARGET,
            "asset_name": self.config.asset_name,
            "executable_path": exe_path.as_ref().map(|p| p.display().to_string()),
            "can_apply": reason.is_none(),
            "cannot_apply_reason": reason,
            "applying": applying,
            "checked_at": cache.checked_at.map(timestamp),
            "source": latest.map(|rel| rel.source),
            "latest_version": latest.map(|rel| rel.tag_name.as_str()),
            "has_update": has_update,
            "release_url": latest.and_then(|rel| rel.release_url.as_deref()),
            "published_at": latest.and_then(|rel| rel.published_at.as_deref()),
            "notes": latest.and_then(|rel| rel.notes.as_deref()),
            "asset_size_bytes": latest.and_then(|rel| rel.asset_size.map(|n| n.to_string())),
            "asset_sha256": latest.and_then(|rel| rel.api_digest.as_ref().or(rel.sums_sha256.as_ref())),
            "last_error": cache.last_error.as_ref(),
        })
    }

    async fn check_latest(
        &self,
        state: &NativeState,
        apply: Option<ApplyBody>,
    ) -> Result<(Arc<ReleaseMetadata>, bool), UpdateFailure> {
        let _guard = self.check_lock.lock().await;
        let result: Result<_, UpdateFailure> = async {
            let mut release = fetch_latest_release(state, &self.config).await?;
            let install = apply.is_some_and(|params| {
                params.force || self.cache.lock().has_update(&release.tag_name)
            });
            // Discovery can use the API digest alone. Installation cross-checks both
            // sources when available, without treating a sums entry as an API digest.
            if install || release.api_digest.is_none() {
                match fetch_sha256_from_sums(state, &release.checksum_url, self.config.asset_name).await {
                    Ok(sum) => {
                        if release.api_digest.as_ref().is_some_and(|api| api != &sum) {
                            return Err(UpdateFailure::new(
                                "checksum_mismatch",
                                "SHA256SUMS.txt disagrees with release asset digest",
                            ));
                        }
                        release.sums_sha256 = Some(sum);
                    }
                    Err(err) if install && release.api_digest.is_none() => return Err(err),
                    Err(err) => tracing::debug!(error = ?err, "release checksum file unavailable"),
                }
            }
            Ok((Arc::new(release), install))
        }
        .await;
        let mut cache = self.cache.lock();
        cache.checked_at = Some(SystemTime::now());
        match &result {
            Ok((metadata, _)) => {
                cache.latest = Some(Arc::clone(metadata));
                cache.last_error = None;
            }
            Err(failure) => {
                cache.last_error = Some(CachedError {
                    code: failure.stage,
                    message: failure.detail.clone(),
                });
            }
        }
        result
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyBody {
    #[serde(default)]
    force: bool,
}

pub(super) async fn get(
    state: &NativeState,
    uri: &Uri,
    id: &RequestId,
) -> Result<Response, ApiError> {
    let query = parse_query(uri, &["refresh"], id)?;
    let refresh = match query.get("refresh").map(String::as_str) {
        None | Some("0" | "false") => false,
        Some("1" | "true") => true,
        Some(_) => return Err(super::invalid_query(id)),
    };
    if refresh {
        state
            .core_update
            .check_latest(state, None)
            .await
            .map_err(|failure| failure.into_api_error(id))?;
    }
    Ok(Json(state.core_update.status_json(state)).into_response())
}

pub(super) async fn apply(
    state: &Arc<NativeState>,
    request: Request,
    id: &RequestId,
) -> Result<Response, ApiError> {
    parse_query(request.uri(), &[], id)?;
    let admin = state.observation.configuration.profile.can_write(&state.settings);
    if !admin {
        return Err(error(
            StatusCode::FORBIDDEN,
            ErrorCode::PermissionDenied,
            "Core updates require administrative write authorization",
            id,
        ));
    }
    let bytes = body::buffered(request.into_body()).await;
    let params = if bytes.is_empty() {
        ApplyBody { force: false }
    } else {
        body::decode(&bytes, || {
            error(
                StatusCode::BAD_REQUEST,
                ErrorCode::InvalidRequest,
                "Invalid core update request body",
                id,
            )
        })?
    };

    let updater = Arc::clone(&state.core_update);
    let (exe_path, reason) = updater.inspect_target(admin);
    if let Some(reason) = reason {
        return Err(error(
            StatusCode::CONFLICT,
            ErrorCode::StateConflict,
            "Core self-update cannot be applied in this environment",
            id,
        )
        .with_details(json!({"reason": reason})));
    }
    let exe_path = exe_path.expect("a writable target has an executable path");
    let permit = Arc::clone(&updater.apply_lock)
        .try_acquire_owned()
        .map_err(|_| {
            error(
                StatusCode::CONFLICT,
                ErrorCode::StateConflict,
                "A core update is already in progress",
                id,
            )
        })?;
    let (metadata, install) = updater
        .check_latest(state, Some(params))
        .await
        .map_err(|failure| failure.into_api_error(id))?;
    if !install {
        return Ok(Json(json!({
            "status": "up_to_date",
            "restarting": false,
            "current_version": crate::VERSION,
            "latest_version": metadata.tag_name,
            "has_update": false,
            "release_url": metadata.release_url,
        }))
        .into_response());
    }

    let downloaded = download_release_asset(state, &metadata.asset_url)
        .await
        .map_err(|failure| failure.into_api_error(id))?;
    let payload_len = downloaded.len();
    let restarting = !updater.config.skip_restart;
    // A dropped HTTP future must not unlock an in-flight rename or skip its restart.
    let (metadata, actual_sha256) = tokio::task::spawn_blocking(move || {
        let expected = metadata
            .api_digest
            .as_ref()
            .or(metadata.sums_sha256.as_ref())
            .expect("installation requires a verified release checksum");
        let actual = sha256_hex(&downloaded);
        if &actual != expected {
            return Err(UpdateFailure::new(
                "checksum_mismatch",
                format!("expected {expected}, got {actual}"),
            ));
        }
        validate_elf_binary(&downloaded, updater.config.expected_elf_machine)?;
        install_binary(&exe_path, downloaded, updater.config.verify_exec)?;
        updater.cache.lock().installed_version = Some(metadata.tag_name.clone());
        if restarting {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    restart_self(&exe_path)
                })
                .await;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::error!(%error, "failed to launch updated honk-core process"),
                    Err(error) => tracing::error!(%error, "core restart worker failed"),
                }
            });
        }
        Ok((metadata, actual))
    })
    .await
    .map_err(|err| UpdateFailure::new("install_failed", err.to_string()).into_api_error(id))?
    .map_err(|failure| failure.into_api_error(id))?;

    Ok(Json(json!({
        "status": if restarting { "restarting" } else { "updated" },
        "restarting": restarting,
        "previous_version": crate::VERSION,
        "installed_version": metadata.tag_name,
        "sha256": actual_sha256,
        "bytes": payload_len.to_string(),
        "release_url": metadata.release_url,
    }))
    .into_response())
}

#[derive(Debug)]
struct UpdateFailure {
    stage: &'static str,
    detail: String,
}

impl UpdateFailure {
    fn new(stage: &'static str, detail: impl Into<String>) -> Self {
        Self {
            stage,
            detail: detail.into(),
        }
    }

    fn into_api_error(self, id: &RequestId) -> ApiError {
        let (status, code, msg): (StatusCode, ErrorCode, &'static str) = match self.stage {
            "checksum_mismatch" | "checksum_unavailable" | "invalid_binary" | "asset_missing"
            | "no_release_found" => (
                StatusCode::BAD_GATEWAY,
                ErrorCode::TemporarilyUnavailable,
                "Core update release validation failed",
            ),
            "install_failed" | "self_check_failed" => (
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::TemporarilyUnavailable,
                "Failed to install updated core binary",
            ),
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorCode::TemporarilyUnavailable,
                "Failed to fetch core update information",
            ),
        };
        error(status, code, msg, id)
            .with_details(json!({"stage": self.stage, "reason": self.detail}))
    }
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: Option<String>,
    published_at: Option<String>,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    size: Option<u64>,
    digest: Option<String>,
    browser_download_url: String,
}

async fn fetch_latest_release(
    state: &NativeState,
    config: &CoreUpdateConfig,
) -> Result<ReleaseMetadata, UpdateFailure> {
    let api_url = Url::parse(&config.api_latest_url)
        .map_err(|e| UpdateFailure::new("invalid_url", e.to_string()))?;
    let reply = fetch_with_fallback(state, api_url, FetchKind::Release).await?;
    match reply.status {
        StatusCode::OK => {
            let release: GithubRelease = serde_json::from_slice(&reply.body)
                .map_err(|e| UpdateFailure::new("invalid_response", e.to_string()))?;
            if release.draft || release.tag_name.trim().is_empty() {
                return Err(UpdateFailure::new("no_release_found", "no published release"));
            }
            let asset = release
                .assets
                .iter()
                .find(|a| a.name == config.asset_name)
                .ok_or_else(|| {
                    UpdateFailure::new(
                        "asset_missing",
                        format!("release {} lacks asset {}", release.tag_name, config.asset_name),
                    )
                })?;
            let checksum_url = release
                .assets
                .iter()
                .find(|a| a.name == CHECKSUM_FILE_NAME)
                .map(|a| a.browser_download_url.clone())
                .unwrap_or_else(|| {
                    format!(
                        "{}/{}/{}",
                        config.download_base_url.trim_end_matches('/'),
                        release.tag_name,
                        CHECKSUM_FILE_NAME
                    )
                });
            let api_digest = asset
                .digest
                .as_deref()
                .and_then(|d| d.strip_prefix("sha256:"))
                .filter(|hex| is_valid_sha256_hex(hex))
                .map(str::to_ascii_lowercase);
            Ok(ReleaseMetadata {
                source: "github_api",
                tag_name: release.tag_name,
                release_url: release.html_url,
                published_at: release.published_at,
                notes: release.body,
                asset_url: asset.browser_download_url.clone(),
                checksum_url,
                asset_size: asset.size,
                api_digest,
                sums_sha256: None,
            })
        }
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
            tracing::info!(
                status = reply.status.as_u16(),
                "GitHub API rate-limited; falling back to releases/latest redirect"
            );
            fetch_latest_via_web_redirect(state, config).await
        }
        StatusCode::NOT_FOUND => Err(UpdateFailure::new(
            "no_release_found",
            "GitHub release endpoint returned 404",
        )),
        status => Err(UpdateFailure::new(
            download_route::status_stage(status),
            format!("HTTP {status}"),
        )),
    }
}

async fn fetch_latest_via_web_redirect(
    state: &NativeState,
    config: &CoreUpdateConfig,
) -> Result<ReleaseMetadata, UpdateFailure> {
    let web_url = Url::parse(&config.web_latest_url)
        .map_err(|e| UpdateFailure::new("invalid_url", e.to_string()))?;
    let reply = fetch_with_fallback(state, web_url.clone(), FetchKind::LatestRedirect).await?;
    if !marked_http::followed_redirect(reply.status) {
        return Err(UpdateFailure::new(
            "http_status_rejected",
            format!("expected redirect from releases/latest, got {}", reply.status),
        ));
    }
    let location = reply
        .location
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| UpdateFailure::new("no_release_found", "redirect without Location"))?;
    let next = web_url
        .join(location)
        .map_err(|e| UpdateFailure::new("invalid_response", e.to_string()))?;
    if next.origin() != web_url.origin() {
        return Err(UpdateFailure::new("invalid_redirect", "unexpected release origin"));
    }
    let tag_name = extract_tag_from_release_url(next.path()).ok_or_else(|| {
        UpdateFailure::new(
            "no_release_found",
            format!("no release tag in redirect target {}", next),
        )
    })?;
    let base = config.download_base_url.trim_end_matches('/');
    let checksum_url = format!("{base}/{tag_name}/{CHECKSUM_FILE_NAME}");
    let asset_url = format!("{base}/{tag_name}/{}", config.asset_name);
    Ok(ReleaseMetadata {
        source: "github_web",
        tag_name,
        release_url: Some(next.into()),
        published_at: None,
        notes: None,
        asset_url,
        checksum_url,
        asset_size: None,
        api_digest: None,
        sums_sha256: None,
    })
}

fn extract_tag_from_release_url(url: &str) -> Option<String> {
    let (_, after) = url.split_once("/releases/tag/")?;
    let tag = after.split(['?', '#']).next()?.trim_matches('/');
    (!tag.is_empty()).then(|| tag.to_owned())
}

async fn fetch_sha256_from_sums(
    state: &NativeState,
    url: &str,
    asset_name: &str,
) -> Result<String, UpdateFailure> {
    let parsed = Url::parse(url).map_err(|e| UpdateFailure::new("invalid_url", e.to_string()))?;
    let reply = fetch_with_fallback(state, parsed, FetchKind::Checksums).await?;
    if reply.status != StatusCode::OK {
        return Err(UpdateFailure::new(
            "checksum_unavailable",
            format!("checksum file returned HTTP {}", reply.status),
        ));
    }
    let text = std::str::from_utf8(&reply.body)
        .map_err(|_| UpdateFailure::new("checksum_unavailable", "checksum file is not UTF-8"))?;
    parse_sha256sums_for_asset(text, asset_name).ok_or_else(|| {
        UpdateFailure::new(
            "checksum_unavailable",
            format!("no SHA-256 entry for {asset_name}"),
        )
    })
}

async fn download_release_asset(
    state: &NativeState,
    url: &str,
) -> Result<Arc<[u8]>, UpdateFailure> {
    let parsed = Url::parse(url).map_err(|e| UpdateFailure::new("invalid_url", e.to_string()))?;
    let reply = fetch_with_fallback(state, parsed, FetchKind::Asset).await?;
    if reply.status != StatusCode::OK {
        return Err(UpdateFailure::new(
            download_route::status_stage(reply.status),
            format!("download returned HTTP {}", reply.status),
        ));
    }
    Ok(reply.body)
}

enum FetchKind {
    Release,
    LatestRedirect,
    Checksums,
    Asset,
}

async fn fetch_with_fallback(
    state: &NativeState,
    mut url: Url,
    kind: FetchKind,
) -> Result<Reply, UpdateFailure> {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::USER_AGENT,
        format!("honk-core/{}", crate::VERSION)
            .parse()
            .expect("valid header"),
    );
    let started = Instant::now();
    let (deadline, max_bytes) = match kind {
        FetchKind::Release => {
            headers.insert(
                http::header::ACCEPT,
                http::HeaderValue::from_static("application/vnd.github+json"),
            );
            (Deadline::from(started + CHECK_TIMEOUT), MAX_API_JSON_BYTES)
        }
        FetchKind::LatestRedirect => (Deadline::from(started + CHECK_TIMEOUT), 0),
        FetchKind::Checksums => (Deadline::from(started + CHECKSUM_TIMEOUT), MAX_CHECKSUM_BYTES),
        FetchKind::Asset => (
            Deadline {
                headers: started + DOWNLOAD_IDLE_TIMEOUT,
                idle: Some((DOWNLOAD_IDLE_TIMEOUT, started + DOWNLOAD_TOTAL_TIMEOUT)),
            },
            MAX_CORE_BINARY_BYTES,
        ),
    };
    let outbounds = Outbounds {
        published: &state.published,
        proxy_registry: &state.proxy_registry,
    };
    let mut continuation = None;

    let mut redirect_count = 0usize;
    loop {
        // Only local HTTP fixtures may use cleartext. Check every redirect too.
        if url.scheme() != "https"
            && !(cfg!(test) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))
        {
            return Err(UpdateFailure::new("invalid_url", "core updates require HTTPS"));
        }
        let req = download_route::Request {
            url: &url,
            headers: &headers,
            wants_body: match kind {
                FetchKind::LatestRedirect => |_, _| false,
                _ => |status, _| status == StatusCode::OK,
            },
            deadline,
            max_bytes,
            bootstrap: None,
        };
        let reply = match outbounds
            .fetch(
                Detour::Routing,
                "core_update.download",
                "core update",
                &req,
                &mut continuation,
            )
            .await
        {
            Ok((reply, _, _)) => reply,
            Err(Failed::Route(_)) | Err(Failed::Stage(_, Some(_))) => {
                // Group has no usable node or proxied dial failed; try direct once.
                download_route::fetch_direct(&req)
                    .await
                    .map_err(|error| UpdateFailure::new(error.stage, format!("fetch failed at {error}")))?
            }
            Err(Failed::Stage(error, None)) => {
                return Err(UpdateFailure::new(error.stage, format!("fetch failed at {error}")));
            }
        };

        if !matches!(kind, FetchKind::LatestRedirect) && marked_http::followed_redirect(reply.status) {
            let location = reply
                .location
                .as_ref()
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| UpdateFailure::new("invalid_redirect", "missing or invalid Location"))?;
            if redirect_count >= MAX_REDIRECTS {
                return Err(UpdateFailure::new(
                    "too_many_redirects",
                    "exceeded redirect limit",
                ));
            }
            redirect_count += 1;
            let next = url
                .join(location)
                .map_err(|e| UpdateFailure::new("invalid_redirect", e.to_string()))?;
            if next.origin() != url.origin() {
                headers.remove(http::header::AUTHORIZATION);
                headers.remove(http::header::COOKIE);
            }
            url = next;
            continue;
        }
        return Ok(reply);
    }
}

fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn parse_sha256sums_for_asset(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((hex, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        if !is_valid_sha256_hex(hex) {
            continue;
        }
        let candidate = rest.trim_start().trim_start_matches('*').trim();
        if Path::new(candidate).file_name() == Some(std::ffi::OsStr::new(asset_name)) {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedVersion {
    core: [u64; 3],
    prerelease: Vec<String>,
    is_post_tag_dev: bool,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let no_build = trimmed.split_once('+').map_or(trimmed, |(version, _)| version);
    let (core_str, suffix) = match no_build.split_once('-') {
        Some((core, rest)) => (core, Some(rest)),
        None => (no_build, None),
    };
    let mut nums = core_str.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    if nums.next().is_some() {
        return None;
    }

    let mut is_post_tag_dev = false;
    let mut prerelease = Vec::new();
    if let Some(rest) = suffix {
        if is_git_describe_suffix(rest) {
            is_post_tag_dev = true;
        } else if !rest.is_empty() {
            prerelease = rest.split('.').map(str::to_string).collect();
        }
    }
    Some(ParsedVersion {
        core: [major, minor, patch],
        prerelease,
        is_post_tag_dev,
    })
}

fn is_git_describe_suffix(suffix: &str) -> bool {
    let suffix = suffix.strip_suffix("-dirty").unwrap_or(suffix);
    let Some((commits, hash_part)) = suffix.split_once('-') else {
        return false;
    };
    !commits.is_empty()
        && commits.bytes().all(|b| b.is_ascii_digit())
        && hash_part
            .strip_prefix('g')
            .is_some_and(|hex| hex.len() >= 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn compare_prerelease(a: &[String], b: &[String]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.is_empty(), b.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (pa, pb) in a.iter().zip(b.iter()) {
                let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => pa.cmp(pb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.len().cmp(&b.len())
        }
    }
}

pub(crate) fn version_is_newer(current: &str, latest: &str) -> bool {
    if current.trim() == latest.trim() {
        return false;
    }
    let (Some(cur), Some(lat)) = (parse_version(current), parse_version(latest)) else {
        return false;
    };
    if lat.core != cur.core {
        return lat.core > cur.core;
    }
    if cur.is_post_tag_dev && lat.prerelease.is_empty() && !lat.is_post_tag_dev {
        // Post-tag git describe build (e.g. v1.0.5-3-gabc) already includes tag v1.0.5.
        return false;
    }
    compare_prerelease(&lat.prerelease, &cur.prerelease) == std::cmp::Ordering::Greater
}

fn validate_elf_binary(
    bytes: &[u8],
    expected_machine: Option<u16>,
) -> Result<(), UpdateFailure> {
    if bytes.len() < 64
        || &bytes[0..4] != ELF_MAGIC
        || bytes[4] != ELF_CLASS_64
        || bytes[5] != ELF_DATA_LSB
    {
        return Err(UpdateFailure::new(
            "invalid_binary",
            "downloaded file is not a valid 64-bit little-endian ELF executable",
        ));
    }
    if let Some(expected) = expected_machine {
        let machine = u16::from_le_bytes([bytes[18], bytes[19]]);
        if machine != expected {
            return Err(UpdateFailure::new(
                "invalid_binary",
                format!("unexpected ELF machine architecture: 0x{machine:04x}"),
            ));
        }
    }
    Ok(())
}

fn resolve_current_executable_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    use std::os::unix::ffi::OsStrExt as _;
    let cleaned = exe
        .as_os_str()
        .as_bytes()
        .strip_suffix(b" (deleted)")
        .map(|bytes| PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
        .unwrap_or(exe);
    cleaned.is_absolute().then_some(cleaned)
}

/// Own only files we created exclusively, including on a failed write or self-check.
struct StagedFile {
    path: PathBuf,
    installed: bool,
}

impl StagedFile {
    fn create(target: &Path) -> std::io::Result<(Self, File)> {
        let path = target.with_file_name(format!(".honk.update.{}", uuid::Uuid::new_v4()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok((Self { path, installed: false }, file))
    }

    fn replace(mut self, target: &Path) -> std::io::Result<()> {
        fs::rename(&self.path, target)?;
        self.installed = true;
        // Once renamed, reporting failure would invite an unsafe second install.
        let parent = target.parent().expect("target directory checked before staging");
        if let Err(error) = File::open(parent).and_then(|dir| dir.sync_all()) {
            tracing::warn!(%error, path = %parent.display(), "could not sync update directory");
        }
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.installed && let Err(error) = fs::remove_file(&self.path) {
            tracing::warn!(%error, path = %self.path.display(), "could not remove staged update");
        }
    }
}

fn install_binary(
    exe_path: &Path,
    bytes: Arc<[u8]>,
    verify_exec: bool,
) -> Result<(), UpdateFailure> {
    let failed = |err: std::io::Error| UpdateFailure::new("install_failed", err.to_string());
    let meta = fs::symlink_metadata(exe_path).map_err(failed)?;
    if !meta.is_file() {
        return Err(UpdateFailure::new("install_failed", "target is not a regular file"));
    }
    let (staged, mut file) = StagedFile::create(exe_path).map_err(failed)?;
    file.write_all(&bytes).map_err(failed)?;
    drop(bytes);
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        chown(&staged.path, Some(meta.uid()), Some(meta.gid())).map_err(failed)?;
    }
    // Preserve ordinary access bits without carrying setuid/setgid into a new executable.
    file.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o777))
        .map_err(failed)?;
    file.sync_all().map_err(failed)?;
    drop(file);
    if verify_exec {
        verify_staged_binary(&staged.path)?;
    }
    staged.replace(exe_path).map_err(failed)
}

fn verify_staged_binary(staged: &Path) -> Result<(), UpdateFailure> {
    use std::process::{Command, Stdio};
    let failed = |err: std::io::Error| UpdateFailure::new("self_check_failed", err.to_string());
    let mut child = Command::new(staged)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    let deadline = std::time::Instant::now() + CHECK_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().map_err(failed)? {
            return if status.success() {
                Ok(())
            } else {
                Err(UpdateFailure::new(
                    "self_check_failed",
                    format!("staged --version exited with {status}"),
                ))
            };
        }
        if std::time::Instant::now() >= deadline {
            child.kill().map_err(failed)?;
            child.wait().map_err(failed)?;
            return Err(UpdateFailure::new("self_check_failed", "staged --version timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn open_max_fd_limit() -> libc::c_int {
    let mut rlim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: rlim points to valid rlimit storage.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) };
    if rc == 0 && rlim.rlim_cur > 0 {
        rlim.rlim_cur.min(65536) as libc::c_int
    } else {
        4096
    }
}

fn resolve_run_dir(exe_path: &Path) -> Option<PathBuf> {
    if let Some(env_run) = std::env::var_os("HONK_RUN_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(env_run));
    }
    exe_path
        .parent()
        .and_then(Path::parent)
        .map(|box_dir| box_dir.join("run"))
        .filter(|run| run.is_dir())
}

fn restart_self(exe_path: &Path) -> anyhow::Result<()> {
    let in_systemd = std::env::var_os("INVOCATION_ID").is_some_and(|v| !v.is_empty())
        && std::env::var_os("HONK_RUN_DIR").is_none_or(|v| v.is_empty());
    if in_systemd {
        tracing::info!("core updated; sending SIGTERM for systemd restart");
        return terminate_current_process();
    }

    let run_dir = resolve_run_dir(exe_path);
    let log_name = format!(
        "{}.log",
        exe_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("honk")
    );
    let log_stdio = run_dir
        .as_ref()
        .map(|dir| dir.join(&log_name))
        .filter(|path| path.is_file())
        .and_then(|path| {
            OpenOptions::new().append(true).open(&path).inspect_err(|error| {
                tracing::warn!(%error, path = %path.display(), "could not reopen core log");
            }).ok()
        });

    let mut cmd = std::process::Command::new(exe_path);
    if let Some(args) = crate::startup_args() {
        cmd.args(args);
    } else {
        cmd.args(std::env::args_os().skip(1));
    }
    cmd.stdin(std::process::Stdio::null());
    if let Some(log_file) = log_stdio {
        let stderr_file = log_file.try_clone()?;
        cmd.stdout(std::process::Stdio::from(log_file))
            .stderr(std::process::Stdio::from(stderr_file));
    } else {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }

    let max_fd = open_max_fd_limit();
    // Keep Command's exec error pipe open until exec succeeds.
    // SAFETY: only async-signal-safe syscalls run after fork.
    unsafe {
        use std::os::unix::process::CommandExt as _;
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // linux/close_range.h. Bionic exposes the syscall but not the flag in libc.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if libc::syscall(
                libc::SYS_close_range,
                3usize,
                libc::c_uint::MAX as usize,
                CLOSE_RANGE_CLOEXEC,
            ) == 0 {
                return Ok(());
            }
            for fd in 3..max_fd {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::EBADF) {
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
    }

    let child = cmd.spawn()?;
    if let Some(dir) = run_dir {
        let box_pid = dir.join("box.pid");
        if box_pid.is_file()
            && let Err(error) = StagedFile::create(&box_pid).and_then(|(staged, mut file)| {
                write!(file, "{}", child.id())?;
                staged.replace(&box_pid)
            })
        {
            tracing::warn!(%error, "could not publish updated core PID");
        }
    }
    tracing::info!(
        child_pid = child.id(),
        path = %exe_path.display(),
        "spawned updated honk-core successor; draining current instance"
    );
    terminate_current_process()
}

fn terminate_current_process() -> anyhow::Result<()> {
    // SAFETY: sending SIGTERM to self triggers clean shutdown and lock release.
    if unsafe { libc::kill(libc::getpid(), libc::SIGTERM) } == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
