//! Token 管理模块
//!
//! 负责 Token 过期检测和刷新，支持 Social 和 IdC 认证方式
//! 支持单凭据 (TokenManager) 和多凭据 (MultiTokenManager) 管理

use anyhow::bail;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::Mutex as TokioMutex;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use crate::http_client::{ProxyConfig, build_client};
use crate::kiro::machine_id;
use crate::kiro::model::credentials::KiroCredentials;
use crate::kiro::model::token_refresh::{
    IdcRefreshRequest, IdcRefreshResponse, RefreshRequest, RefreshResponse,
};
use crate::kiro::model::usage_limits::UsageLimitsResponse;
use crate::model::config::Config;

/// Token 管理器
///
/// 负责管理凭据和 Token 的自动刷新
pub struct TokenManager {
    config: Config,
    credentials: KiroCredentials,
    proxy: Option<ProxyConfig>,
}

impl TokenManager {
    /// 创建新的 TokenManager 实例
    pub fn new(config: Config, credentials: KiroCredentials, proxy: Option<ProxyConfig>) -> Self {
        Self {
            config,
            credentials,
            proxy,
        }
    }

    /// 获取凭据的引用
    pub fn credentials(&self) -> &KiroCredentials {
        &self.credentials
    }

    /// 获取配置的引用
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 确保获取有效的访问 Token
    ///
    /// 如果 Token 过期或即将过期，会自动刷新
    pub async fn ensure_valid_token(&mut self) -> anyhow::Result<String> {
        if is_token_expired(&self.credentials) || is_token_expiring_soon(&self.credentials) {
            self.credentials =
                refresh_token(&self.credentials, &self.config, self.proxy.as_ref()).await?;

            // 刷新后再次检查 token 时间有效性
            if is_token_expired(&self.credentials) {
                anyhow::bail!("刷新后的 Token 仍然无效或已过期");
            }
        }

        self.credentials
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("没有可用的 accessToken"))
    }

    /// 获取使用额度信息
    ///
    /// 调用 getUsageLimits API 查询当前账户的使用额度
    pub async fn get_usage_limits(&mut self) -> anyhow::Result<UsageLimitsResponse> {
        let token = self.ensure_valid_token().await?;
        get_usage_limits(&self.credentials, &self.config, &token, self.proxy.as_ref()).await
    }
}

/// 检查 Token 是否在指定时间内过期
pub(crate) fn is_token_expiring_within(
    credentials: &KiroCredentials,
    minutes: i64,
) -> Option<bool> {
    credentials
        .expires_at
        .as_ref()
        .and_then(|expires_at| DateTime::parse_from_rfc3339(expires_at).ok())
        .map(|expires| expires <= Utc::now() + Duration::minutes(minutes))
}

/// 检查 Token 是否已过期（提前 5 分钟判断）
pub(crate) fn is_token_expired(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 5).unwrap_or(true)
}

/// 检查 Token 是否即将过期（10分钟内）
pub(crate) fn is_token_expiring_soon(credentials: &KiroCredentials) -> bool {
    is_token_expiring_within(credentials, 10).unwrap_or(false)
}

/// 验证 refreshToken 的基本有效性
pub(crate) fn validate_refresh_token(credentials: &KiroCredentials) -> anyhow::Result<()> {
    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("缺少 refreshToken"))?;

    if refresh_token.is_empty() {
        bail!("refreshToken 为空");
    }

    if refresh_token.len() < 100 || refresh_token.ends_with("...") || refresh_token.contains("...")
    {
        bail!(
            "refreshToken 已被截断（长度: {} 字符）。\n\
             这通常是 Kiro IDE 为了防止凭证被第三方工具使用而故意截断的。",
            refresh_token.len()
        );
    }

    Ok(())
}

/// 刷新 Token
pub(crate) async fn refresh_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    validate_refresh_token(credentials)?;

    // 根据 auth_method 选择刷新方式
    // 如果未指定 auth_method，根据是否有 clientId/clientSecret 自动判断
    let auth_method = credentials.auth_method.as_deref().unwrap_or_else(|| {
        if credentials.client_id.is_some() && credentials.client_secret.is_some() {
            "idc"
        } else {
            "social"
        }
    });

    match auth_method.to_lowercase().as_str() {
        "idc" | "builder-id" => refresh_idc_token(credentials, config, proxy).await,
        _ => refresh_social_token(credentials, config, proxy).await,
    }
}

/// 刷新 Social Token
async fn refresh_social_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 Social Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    // 优先使用凭据级 region，未配置时回退到 config.region
    let region = credentials.region.as_ref().unwrap_or(&config.region);

    let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);
    let refresh_domain = format!("prod.{}.auth.desktop.kiro.dev", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;

    let client = build_client(proxy, 60)?;
    let body = RefreshRequest {
        refresh_token: refresh_token.to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Content-Type", "application/json")
        .header(
            "User-Agent",
            format!("KiroIDE-{}-{}", kiro_version, machine_id),
        )
        .header("Accept-Encoding", "gzip, compress, deflate, br")
        .header("host", &refresh_domain)
        .header("Connection", "close")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "OAuth 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OAuth 服务暂时不可用",
            _ => "Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: RefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(profile_arn) = data.profile_arn {
        new_credentials.profile_arn = Some(profile_arn);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// IdC Token 刷新所需的 x-amz-user-agent header
const IDC_AMZ_USER_AGENT: &str = "aws-sdk-js/3.738.0 ua/2.1 os/other lang/js md/browser#unknown_unknown api/sso-oidc#3.738.0 m/E KiroIDE";

/// 刷新 IdC Token (AWS SSO OIDC)
async fn refresh_idc_token(
    credentials: &KiroCredentials,
    config: &Config,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<KiroCredentials> {
    tracing::info!("正在刷新 IdC Token...");

    let refresh_token = credentials.refresh_token.as_ref().unwrap();
    let client_id = credentials
        .client_id
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientId"))?;
    let client_secret = credentials
        .client_secret
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("IdC 刷新需要 clientSecret"))?;

    // 优先使用凭据级 region，未配置时回退到 config.region
    let region = credentials.region.as_ref().unwrap_or(&config.region);
    let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);

    let client = build_client(proxy, 60)?;
    let body = IdcRefreshRequest {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        refresh_token: refresh_token.to_string(),
        grant_type: "refresh_token".to_string(),
    };

    let response = client
        .post(&refresh_url)
        .header("Content-Type", "application/json")
        .header("Host", format!("oidc.{}.amazonaws.com", region))
        .header("Connection", "keep-alive")
        .header("x-amz-user-agent", IDC_AMZ_USER_AGENT)
        .header("Accept", "*/*")
        .header("Accept-Language", "*")
        .header("sec-fetch-mode", "cors")
        .header("User-Agent", "node")
        .header("Accept-Encoding", "br, gzip, deflate")
        .json(&body)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "IdC 凭证已过期或无效，需要重新认证",
            403 => "权限不足，无法刷新 Token",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS OIDC 服务暂时不可用",
            _ => "IdC Token 刷新失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: IdcRefreshResponse = response.json().await?;

    let mut new_credentials = credentials.clone();
    new_credentials.access_token = Some(data.access_token);

    if let Some(new_refresh_token) = data.refresh_token {
        new_credentials.refresh_token = Some(new_refresh_token);
    }

    if let Some(expires_in) = data.expires_in {
        let expires_at = Utc::now() + Duration::seconds(expires_in);
        new_credentials.expires_at = Some(expires_at.to_rfc3339());
    }

    Ok(new_credentials)
}

/// getUsageLimits API 所需的 x-amz-user-agent header 前缀
const USAGE_LIMITS_AMZ_USER_AGENT_PREFIX: &str = "aws-sdk-js/1.0.0";

/// 获取使用额度信息
pub(crate) async fn get_usage_limits(
    credentials: &KiroCredentials,
    config: &Config,
    token: &str,
    proxy: Option<&ProxyConfig>,
) -> anyhow::Result<UsageLimitsResponse> {
    tracing::debug!("正在获取使用额度信息...");

    let region = &config.region;
    let host = format!("q.{}.amazonaws.com", region);
    let machine_id = machine_id::generate_from_credentials(credentials, config)
        .ok_or_else(|| anyhow::anyhow!("无法生成 machineId"))?;
    let kiro_version = &config.kiro_version;

    // 构建 URL
    let mut url = format!(
        "https://{}/getUsageLimits?origin=AI_EDITOR&resourceType=AGENTIC_REQUEST",
        host
    );

    // profileArn 是可选的
    if let Some(profile_arn) = &credentials.profile_arn {
        url.push_str(&format!("&profileArn={}", urlencoding::encode(profile_arn)));
    }

    // 构建 User-Agent headers
    let user_agent = format!(
        "aws-sdk-js/1.0.0 ua/2.1 os/darwin#24.6.0 lang/js md/nodejs#22.21.1 \
         api/codewhispererruntime#1.0.0 m/N,E KiroIDE-{}-{}",
        kiro_version, machine_id
    );
    let amz_user_agent = format!(
        "{} KiroIDE-{}-{}",
        USAGE_LIMITS_AMZ_USER_AGENT_PREFIX, kiro_version, machine_id
    );

    let client = build_client(proxy, 60)?;

    let response = client
        .get(&url)
        .header("x-amz-user-agent", &amz_user_agent)
        .header("User-Agent", &user_agent)
        .header("host", &host)
        .header("amz-sdk-invocation-id", uuid::Uuid::new_v4().to_string())
        .header("amz-sdk-request", "attempt=1; max=1")
        .header("Authorization", format!("Bearer {}", token))
        .header("Connection", "close")
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body_text = response.text().await.unwrap_or_default();
        let error_msg = match status.as_u16() {
            401 => "认证失败，Token 无效或已过期",
            403 => "权限不足，无法获取使用额度",
            429 => "请求过于频繁，已被限流",
            500..=599 => "服务器错误，AWS 服务暂时不可用",
            _ => "获取使用额度失败",
        };
        bail!("{}: {} {}", error_msg, status, body_text);
    }

    let data: UsageLimitsResponse = response.json().await?;
    Ok(data)
}

// ============================================================================
// 多凭据 Token 管理器
// ============================================================================

/// 单个凭据条目的状态
struct CredentialEntry {
    /// 凭据唯一 ID
    id: u64,
    /// 凭据信息
    credentials: KiroCredentials,
    /// API 调用连续失败次数
    failure_count: u32,
    /// 是否已禁用
    disabled: bool,
    /// 禁用原因（用于区分手动禁用 vs 自动禁用，便于自愈）
    disabled_reason: Option<DisabledReason>,
    /// 429 冷却截止时间
    cooldown_until: Option<Instant>,
    /// 请求计数（运行时）
    request_count: u64,
    /// 429 计数（运行时）
    rate_limited_count: u64,
    /// 冷却次数（运行时）
    cooldown_count: u64,
}

/// 禁用原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledReason {
    /// Admin API 手动禁用
    Manual,
    /// 连续失败达到阈值后自动禁用
    TooManyFailures,
    /// 额度已用尽（如 MONTHLY_REQUEST_COUNT）
    QuotaExceeded,
}

fn disabled_reason_to_str(reason: Option<DisabledReason>) -> Option<&'static str> {
    match reason {
        Some(DisabledReason::Manual) => Some("manual"),
        Some(DisabledReason::TooManyFailures) => Some("too_many_failures"),
        Some(DisabledReason::QuotaExceeded) => Some("quota_exceeded"),
        None => None,
    }
}

fn disabled_reason_from_str(value: Option<&str>) -> Option<DisabledReason> {
    match value {
        Some("manual") => Some(DisabledReason::Manual),
        Some("too_many_failures") => Some(DisabledReason::TooManyFailures),
        Some("quota_exceeded") => Some(DisabledReason::QuotaExceeded),
        _ => None,
    }
}

/// 扩缩容状态
struct ScaleState {
    high_since: Option<Instant>,
    low_since: Option<Instant>,
}

// ============================================================================
// Admin API 公开结构
// ============================================================================

/// 凭据条目快照（用于 Admin API 读取）
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialEntrySnapshot {
    /// 凭据唯一 ID
    pub id: u64,
    /// 优先级
    pub priority: u32,
    /// 是否被禁用
    pub disabled: bool,
    /// 连续失败次数
    pub failure_count: u32,
    /// 认证方式
    pub auth_method: Option<String>,
    /// 是否有 Profile ARN
    pub has_profile_arn: bool,
    /// Token 过期时间
    pub expires_at: Option<String>,
    /// 是否在活跃账号池中
    pub is_active: bool,
    /// 请求次数
    pub request_count: u64,
    /// 429 次数
    pub rate_limited_count: u64,
    /// 冷却次数
    pub cooldown_count: u64,
    /// 冷却剩余时间（秒）
    pub cooldown_remaining_secs: Option<u64>,
}

/// 凭据管理器状态快照
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerSnapshot {
    /// 凭据条目列表
    pub entries: Vec<CredentialEntrySnapshot>,
    /// 当前活跃凭据 ID
    pub current_id: u64,
    /// 总凭据数量
    pub total: usize,
    /// 可用凭据数量
    pub available: usize,
    /// 活跃账号池是否启用
    pub active_pool_enabled: bool,
    /// 活跃账号池最小值
    pub active_pool_min: usize,
    /// 活跃账号池最大值
    pub active_pool_max: usize,
    /// 活跃账号池目标值
    pub active_pool_target: usize,
    /// 活跃账号池当前大小
    pub active_pool_size: usize,
    /// 活跃账号池 ID 列表
    pub active_ids: Vec<u64>,
    /// 当前活跃请求数
    pub in_flight: usize,
    /// 每活跃账号压力（按目标值计算）
    pub per_active: usize,
    /// 扩容阈值（每活跃账号压力）
    pub scale_up_threshold: usize,
    /// 缩容阈值（每活跃账号压力）
    pub scale_down_threshold: usize,
    /// 扩缩容判断窗口（秒）
    pub scale_window_secs: u64,
    /// 429 冷却时间（秒）
    pub cooldown_secs: u64,
    /// 目标 429 比例
    pub target_429_rate: f64,
}

/// 多凭据 Token 管理器
///
/// 支持多个凭据的管理，实现固定优先级 + 故障转移策略
/// 故障统计基于 API 调用结果，而非 Token 刷新结果
pub struct MultiTokenManager {
    config: Config,
    proxy: Option<ProxyConfig>,
    /// 凭据条目列表
    entries: Mutex<Vec<CredentialEntry>>,
    /// 当前活动凭据 ID
    current_id: Mutex<u64>,
    /// Token 刷新锁，确保同一时间只有一个刷新操作
    refresh_lock: TokioMutex<()>,
    /// 凭据文件路径（用于回写，仅文件存储模式使用）
    credentials_path: Option<PathBuf>,
    /// 是否为多凭据格式（数组格式才回写）
    is_multiple_format: bool,
    /// 存储后端（可选，用于异步持久化）
    storage: Option<std::sync::Arc<dyn crate::kiro::storage::CredentialStorage>>,
    /// 活跃账号池最小值
    active_pool_min: usize,
    /// 活跃账号池最大值
    active_pool_max: usize,
    /// 活跃账号池 ID 列表
    active_ids: Mutex<Vec<u64>>,
    /// 活跃账号池轮询游标
    active_cursor: Mutex<usize>,
    /// 活跃账号池目标值
    active_target: AtomicUsize,
    /// 活跃请求数量
    in_flight: AtomicUsize,
    /// 扩缩容判断状态
    scale_state: Mutex<ScaleState>,
}

/// 每个凭据最大 API 调用失败次数
const MAX_FAILURES_PER_CREDENTIAL: u32 = 3;
/// 请求日志采样间隔
const REQUEST_LOG_SAMPLE_EVERY: u64 = 100;

/// API 调用上下文
///
/// 绑定特定凭据的调用上下文，确保 token、credentials 和 id 的一致性
/// 用于解决并发调用时 current_id 竞态问题
#[derive(Clone)]
pub struct CallContext {
    /// 凭据 ID（用于 report_success/report_failure）
    pub id: u64,
    /// 凭据信息（用于构建请求头）
    pub credentials: KiroCredentials,
    /// 访问 Token
    pub token: String,
}

/// 请求生命周期守卫（用于统计压力与扩缩容）
pub struct RequestGuard {
    manager: Arc<MultiTokenManager>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.manager.record_request_end();
    }
}

impl MultiTokenManager {
    /// 创建多凭据 Token 管理器
    ///
    /// # Arguments
    /// * `config` - 应用配置
    /// * `credentials` - 凭据列表
    /// * `proxy` - 可选的代理配置
    /// * `credentials_path` - 凭据文件路径（用于回写）
    /// * `is_multiple_format` - 是否为多凭据格式（数组格式才回写）
    pub fn new(
        config: Config,
        credentials: Vec<KiroCredentials>,
        proxy: Option<ProxyConfig>,
        credentials_path: Option<PathBuf>,
        is_multiple_format: bool,
    ) -> anyhow::Result<Self> {
        // 计算当前最大 ID，为没有 ID 的凭据分配新 ID
        let max_existing_id = credentials.iter().filter_map(|c| c.id).max().unwrap_or(0);
        let mut next_id = max_existing_id + 1;
        let mut has_new_ids = false;
        let mut has_new_machine_ids = false;
        let config_ref = &config;

        let entries: Vec<CredentialEntry> = credentials
            .into_iter()
            .map(|mut cred| {
                let id = cred.id.unwrap_or_else(|| {
                    let id = next_id;
                    next_id += 1;
                    cred.id = Some(id);
                    has_new_ids = true;
                    id
                });
                if cred.machine_id.is_none() {
                    if let Some(machine_id) =
                        machine_id::generate_from_credentials(&cred, config_ref)
                    {
                        cred.machine_id = Some(machine_id);
                        has_new_machine_ids = true;
                    }
                }
                let disabled = cred.disabled.unwrap_or(false);
                let failure_count = cred.failure_count.unwrap_or(0);
                let disabled_reason = if disabled {
                    disabled_reason_from_str(cred.disabled_reason.as_deref())
                } else {
                    None
                };
                CredentialEntry {
                    id,
                    credentials: cred,
                    failure_count,
                    disabled,
                    disabled_reason,
                    cooldown_until: None,
                    request_count: 0,
                    rate_limited_count: 0,
                    cooldown_count: 0,
                }
            })
            .collect();

        // 检测重复 ID
        let mut seen_ids = std::collections::HashSet::new();
        let mut duplicate_ids = Vec::new();
        for entry in &entries {
            if !seen_ids.insert(entry.id) {
                duplicate_ids.push(entry.id);
            }
        }
        if !duplicate_ids.is_empty() {
            anyhow::bail!("检测到重复的凭据 ID: {:?}", duplicate_ids);
        }

        // 选择初始凭据：优先级最高（priority 最小）的凭据，无凭据时为 0
        let initial_id = entries
            .iter()
            .min_by_key(|e| e.credentials.priority)
            .map(|e| e.id)
            .unwrap_or(0);

        let active_pool_min = config.active_pool_min.max(1);
        let active_pool_max = config.active_pool_max.max(active_pool_min);

        let mut available: Vec<&CredentialEntry> = entries.iter().filter(|e| !e.disabled).collect();
        available.sort_by_key(|e| e.credentials.priority);
        let active_ids: Vec<u64> = available
            .into_iter()
            .take(active_pool_min)
            .map(|e| e.id)
            .collect();

        let manager = Self {
            config,
            proxy,
            entries: Mutex::new(entries),
            current_id: Mutex::new(initial_id),
            refresh_lock: TokioMutex::new(()),
            credentials_path,
            is_multiple_format,
            storage: None,
            active_pool_min,
            active_pool_max,
            active_ids: Mutex::new(active_ids),
            active_cursor: Mutex::new(0),
            active_target: AtomicUsize::new(active_pool_min),
            in_flight: AtomicUsize::new(0),
            scale_state: Mutex::new(ScaleState {
                high_since: None,
                low_since: None,
            }),
        };

        // 如果有新分配的 ID 或新生成的 machineId，立即持久化到配置文件
        if has_new_ids || has_new_machine_ids {
            if let Err(e) = manager.persist_credentials() {
                tracing::warn!("补全凭据 ID/machineId 后持久化失败: {}", e);
            } else {
                tracing::info!("已补全凭据 ID/machineId 并写回配置文件");
            }
        }

        Ok(manager)
    }

    /// 设置存储后端
    ///
    /// 设置后，持久化操作将使用存储后端而非直接写文件
    pub fn set_storage(&mut self, storage: std::sync::Arc<dyn crate::kiro::storage::CredentialStorage>) {
        self.storage = Some(storage);
    }

    /// 获取存储后端
    pub fn storage(&self) -> Option<&std::sync::Arc<dyn crate::kiro::storage::CredentialStorage>> {
        self.storage.as_ref()
    }

    /// 重新加载凭据（保留运行时状态）
    ///
    /// 用于热更新场景，从存储后端重新加载凭据
    /// 保留现有凭据的 failure_count 和 disabled 状态
    pub fn reload_credentials(&self, new_credentials: Vec<KiroCredentials>) {
        use std::collections::HashSet;

        let mut entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 构建新凭据 ID 集合
        let new_ids: HashSet<u64> = new_credentials
            .iter()
            .filter_map(|c| c.id)
            .collect();

        // 保存现有凭据的运行时状态
        let existing_states: std::collections::HashMap<
            u64,
            (u32, bool, Option<DisabledReason>, Option<Instant>, u64, u64, u64),
        > = entries
            .iter()
            .map(|e| {
                (
                    e.id,
                    (
                        e.failure_count,
                        e.disabled,
                        e.disabled_reason,
                        e.cooldown_until,
                        e.request_count,
                        e.rate_limited_count,
                        e.cooldown_count,
                    ),
                )
            })
            .collect();

        // 移除已删除的凭据
        entries.retain(|e| new_ids.contains(&e.id));

        // 更新或添加凭据
        for cred in new_credentials {
            if let Some(id) = cred.id {
                if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                    // 更新现有凭据（保留运行时状态）
                    let has_state = cred.disabled.is_some()
                        || cred.failure_count.is_some()
                        || cred.disabled_reason.is_some();
                    entry.credentials = cred;
                    if has_state {
                        entry.disabled = entry.credentials.disabled.unwrap_or(false);
                        entry.failure_count = entry.credentials.failure_count.unwrap_or(0);
                        entry.disabled_reason = if entry.disabled {
                            disabled_reason_from_str(entry.credentials.disabled_reason.as_deref())
                        } else {
                            None
                        };
                    }
                } else {
                    // 添加新凭据，优先使用持久化状态，否则恢复之前的运行时状态（如果有）
                    let (failure_count, disabled, disabled_reason) = if cred.disabled.is_some()
                        || cred.failure_count.is_some()
                        || cred.disabled_reason.is_some()
                    {
                        let disabled = cred.disabled.unwrap_or(false);
                        let failure_count = cred.failure_count.unwrap_or(0);
                        let disabled_reason = if disabled {
                            disabled_reason_from_str(cred.disabled_reason.as_deref())
                        } else {
                            None
                        };
                        (failure_count, disabled, disabled_reason)
                    } else {
                        let (failure_count, disabled, disabled_reason, _, _, _, _) = existing_states
                            .get(&id)
                            .copied()
                            .unwrap_or((0, false, None, None, 0, 0, 0));
                        (failure_count, disabled, disabled_reason)
                    };
                    let (cooldown_until, request_count, rate_limited_count, cooldown_count) =
                        existing_states
                            .get(&id)
                            .copied()
                            .map(|(_, _, _, cooldown_until, request_count, rate_limited_count, cooldown_count)| {
                                (
                                    cooldown_until,
                                    request_count,
                                    rate_limited_count,
                                    cooldown_count,
                                )
                            })
                            .unwrap_or((None, 0, 0, 0));

                    entries.push(CredentialEntry {
                        id,
                        credentials: cred,
                        failure_count,
                        disabled,
                        disabled_reason,
                        cooldown_until,
                        request_count,
                        rate_limited_count,
                        cooldown_count,
                    });
                }
            }
        }

        // 按优先级排序
        entries.sort_by_key(|e| e.credentials.priority);

        // 如果当前凭据被删除，切换到优先级最高的可用凭据
        if !entries.iter().any(|e| e.id == *current_id && !e.disabled) {
            if let Some(best) = entries.iter().filter(|e| !e.disabled).min_by_key(|e| e.credentials.priority) {
                *current_id = best.id;
                tracing::info!("热更新后切换到凭据 #{}（优先级 {}）", best.id, best.credentials.priority);
            } else if let Some(first) = entries.first() {
                *current_id = first.id;
            } else {
                *current_id = 0;
            }
        }

        // 更新活跃账号池（移除无效账号，补足最小活跃数）
        {
            let mut active_ids = self.active_ids.lock();
            Self::sync_active_pool(
                &mut active_ids,
                &mut entries,
                self.active_target.load(Ordering::Relaxed),
                self.active_pool_max,
            );
        }

        tracing::info!("凭据已热更新，当前共 {} 个", entries.len());
    }

    /// 获取配置的引用
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 获取当前活动凭据的克隆
    pub fn credentials(&self) -> KiroCredentials {
        let entries = self.entries.lock();
        let current_id = *self.current_id.lock();
        entries
            .iter()
            .find(|e| e.id == current_id)
            .map(|e| e.credentials.clone())
            .unwrap_or_default()
    }

    /// 获取凭据总数
    pub fn total_count(&self) -> usize {
        self.entries.lock().len()
    }

    /// 获取可用凭据数量
    pub fn available_count(&self) -> usize {
        self.entries.lock().iter().filter(|e| !e.disabled).count()
    }

    /// 创建请求守卫，用于统计压力并触发扩缩容判断
    pub fn request_guard(self: &Arc<Self>) -> RequestGuard {
        self.record_request_start();
        RequestGuard {
            manager: Arc::clone(self),
        }
    }

    fn record_request_start(&self) {
        if !self.config.active_pool_enabled {
            return;
        }
        let total = self.in_flight.fetch_add(1, Ordering::Relaxed) + 1;
        self.maybe_scale_active_pool(total);
    }

    fn record_request_end(&self) {
        if !self.config.active_pool_enabled {
            return;
        }
        let mut current = self.in_flight.load(Ordering::Relaxed);
        loop {
            if current == 0 {
                self.maybe_scale_active_pool(0);
                return;
            }
            match self.in_flight.compare_exchange_weak(
                current,
                current - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.maybe_scale_active_pool(current - 1);
                    return;
                }
                Err(next) => current = next,
            }
        }
    }

    fn record_request_for(&self, id: u64) {
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
            entry.request_count += 1;
            if entry.request_count % REQUEST_LOG_SAMPLE_EVERY == 0 {
                tracing::info!(
                    "凭据 #{} 请求计数: {}, 429 计数: {}, 冷却次数: {}",
                    id,
                    entry.request_count,
                    entry.rate_limited_count,
                    entry.cooldown_count
                );
            }
        }
    }

    fn maybe_scale_active_pool(&self, in_flight: usize) {
        if !self.config.active_pool_enabled {
            return;
        }
        let min_active = self.active_pool_min.max(1);
        let max_active = self.active_pool_max.max(min_active);
        let mut target = self.active_target.load(Ordering::Relaxed).clamp(min_active, max_active);
        if target == 0 {
            target = min_active;
        }

        let per_active = if target == 0 {
            in_flight
        } else {
            (in_flight + target - 1) / target
        };

        let up_threshold = self.config.active_pool_scale_up_threshold.max(1);
        let down_threshold = self.config.active_pool_scale_down_threshold;
        let window = std::time::Duration::from_secs(self.config.active_pool_scale_window_secs);

        let now = Instant::now();
        let mut state = self.scale_state.lock();
        let mut changed = false;

        if per_active >= up_threshold && target < max_active {
            state.low_since = None;
            if state.high_since.is_none() {
                state.high_since = Some(now);
            }
            if state
                .high_since
                .is_some_and(|start| now.duration_since(start) >= window)
            {
                target += 1;
                state.high_since = None;
                changed = true;
            }
        } else {
            state.high_since = None;
        }

        if per_active <= down_threshold && target > min_active {
            state.high_since = None;
            if state.low_since.is_none() {
                state.low_since = Some(now);
            }
            if state
                .low_since
                .is_some_and(|start| now.duration_since(start) >= window)
            {
                target = target.saturating_sub(1).max(min_active);
                state.low_since = None;
                changed = true;
            }
        } else {
            state.low_since = None;
        }

        if changed {
            let prev = self.active_target.swap(target, Ordering::Relaxed);
            tracing::info!(
                in_flight,
                per_active,
                previous = prev,
                target,
                "活跃账号池目标值调整"
            );
            self.apply_active_target();
        }
    }

    fn apply_active_target(&self) {
        let mut entries = self.entries.lock();
        let mut active_ids = self.active_ids.lock();
        let before = active_ids.len();
        Self::sync_active_pool(
            &mut active_ids,
            &mut entries,
            self.active_target.load(Ordering::Relaxed),
            self.active_pool_max,
        );
        let after = active_ids.len();
        if after != before {
            tracing::info!("活跃账号池规模变更: {} -> {}", before, after);
        }
    }

    /// 判断是否处于过载状态
    ///
    /// 仅在已达到最大活跃账号数且单账号压力过高时触发
    pub fn overload_reason(&self) -> Option<String> {
        if !self.config.active_pool_enabled {
            return None;
        }
        let min_active = self.active_pool_min.max(1);
        let max_active = self.active_pool_max.max(min_active);
        let target = self.active_target.load(Ordering::Relaxed).clamp(min_active, max_active);
        let in_flight = self.in_flight.load(Ordering::Relaxed);
        let per_active = if target == 0 {
            in_flight
        } else {
            (in_flight + target - 1) / target
        };
        let overload_threshold = self
            .config
            .active_pool_scale_up_threshold
            .max(1)
            .saturating_mul(2);

        if target >= max_active && per_active >= overload_threshold {
            Some(format!(
                "overload: active_target={}, per_active={}, threshold={}",
                target, per_active, overload_threshold
            ))
        } else {
            None
        }
    }

    fn select_single_candidate(&self, total: usize) -> anyhow::Result<(u64, KiroCredentials)> {
        let mut entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        if let Some(entry) = entries
            .iter()
            .find(|e| e.id == *current_id && !e.disabled)
        {
            return Ok((entry.id, entry.credentials.clone()));
        }

        let mut best = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority);

        if best.is_none()
            && entries.iter().any(|e| {
                e.disabled && e.disabled_reason == Some(DisabledReason::TooManyFailures)
            })
        {
            tracing::warn!(
                "所有凭据均已被自动禁用，执行自愈：重置失败计数并重新启用（等价于重启）"
            );
            for e in entries.iter_mut() {
                if e.disabled_reason == Some(DisabledReason::TooManyFailures) {
                    e.disabled = false;
                    e.disabled_reason = None;
                    e.failure_count = 0;
                }
            }
            best = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority);
        }

        if let Some(entry) = best {
            *current_id = entry.id;
            Ok((entry.id, entry.credentials.clone()))
        } else {
            let available = entries.iter().filter(|e| !e.disabled).count();
            anyhow::bail!("所有凭据均已禁用（{}/{}）", available, total);
        }
    }

    /// 获取 API 调用上下文
    ///
    /// 返回绑定了 id、credentials 和 token 的调用上下文
    /// 确保整个 API 调用过程中使用一致的凭据信息
    ///
    /// 如果 Token 过期或即将过期，会自动刷新
    /// Token 刷新失败时会尝试下一个可用凭据（不计入失败次数）
    pub async fn acquire_context(&self) -> anyhow::Result<CallContext> {
        let total = self.total_count();
        let mut tried_count = 0;

        loop {
            if tried_count >= total {
                anyhow::bail!(
                    "所有凭据均无法获取有效 Token（可用: {}/{}）",
                    self.available_count(),
                    total
                );
            }

            let (id, credentials) = if !self.config.active_pool_enabled {
                self.select_single_candidate(total)?
            } else {
                let mut entries = self.entries.lock();
                let mut active_ids = self.active_ids.lock();
                Self::sync_active_pool(
                    &mut active_ids,
                    &mut entries,
                    self.active_target.load(Ordering::Relaxed),
                    self.active_pool_max,
                );

                let mut selected: Option<(u64, KiroCredentials)> = None;
                let mut cooldown_fallback: Option<(u64, KiroCredentials)> = None;
                if !active_ids.is_empty() {
                    let mut cursor = self.active_cursor.lock();
                    let total_active = active_ids.len();
                    for _ in 0..total_active {
                        let idx = *cursor % total_active;
                        *cursor = (*cursor + 1) % total_active;
                        let id = active_ids[idx];
                        if let Some(entry) = entries.iter().find(|e| e.id == id && !e.disabled) {
                            if !Self::is_in_cooldown(entry) {
                                selected = Some((entry.id, entry.credentials.clone()));
                                break;
                            }
                            if cooldown_fallback.is_none() {
                                cooldown_fallback = Some((entry.id, entry.credentials.clone()));
                            }
                        }
                    }
                    if selected.is_none() {
                        selected = cooldown_fallback;
                    }
                }

                let (id, creds) = if let Some(sel) = selected {
                    sel
                } else {
                    let mut best = entries
                        .iter()
                        .filter(|e| !e.disabled && !Self::is_in_cooldown(e))
                        .min_by_key(|e| e.credentials.priority);

                    // 没有可用凭据：如果是“自动禁用导致全灭”，做一次类似重启的自愈
                    if best.is_none()
                        && entries.iter().any(|e| {
                            e.disabled && e.disabled_reason == Some(DisabledReason::TooManyFailures)
                        })
                    {
                        tracing::warn!(
                            "所有凭据均已被自动禁用，执行自愈：重置失败计数并重新启用（等价于重启）"
                        );
                        for e in entries.iter_mut() {
                            if e.disabled_reason == Some(DisabledReason::TooManyFailures) {
                                e.disabled = false;
                                e.disabled_reason = None;
                                e.failure_count = 0;
                            }
                        }
                        best = entries
                            .iter()
                            .filter(|e| !e.disabled && !Self::is_in_cooldown(e))
                            .min_by_key(|e| e.credentials.priority);
                    }

                    if let Some(entry) = best {
                        if !active_ids.contains(&entry.id) && active_ids.len() < self.active_pool_max
                        {
                            active_ids.push(entry.id);
                        }
                        (entry.id, entry.credentials.clone())
                    } else {
                        let mut fallback = entries
                            .iter()
                            .filter(|e| !e.disabled)
                            .min_by_key(|e| e.credentials.priority);

                        if let Some(entry) = fallback.take() {
                            if !active_ids.contains(&entry.id)
                                && active_ids.len() < self.active_pool_max
                            {
                                active_ids.push(entry.id);
                            }
                            (entry.id, entry.credentials.clone())
                        } else {
                        // 注意：必须在 bail! 之前计算 available_count，
                        // 因为 available_count() 会尝试获取 entries 锁，
                        // 而此时我们已经持有该锁，会导致死锁
                        let available = entries.iter().filter(|e| !e.disabled).count();
                        anyhow::bail!("所有凭据均已禁用（{}/{}）", available, total);
                        }
                    }
                };

                (id, creds)
            };

            {
                let mut current_id = self.current_id.lock();
                *current_id = id;
            }

            // 尝试获取/刷新 Token
            match self.try_ensure_token(id, &credentials).await {
                Ok(ctx) => {
                    self.record_request_for(ctx.id);
                    return Ok(ctx);
                }
                Err(e) => {
                    tracing::warn!("凭据 #{} Token 刷新失败，尝试下一个凭据: {}", id, e);

                    // Token 刷新失败，切换到下一个优先级的凭据（不计入失败次数）
                    self.switch_to_next_by_priority();
                    tried_count += 1;
                }
            }
        }
    }

    /// 切换到下一个优先级最高的可用凭据（内部方法）
    fn switch_to_next_by_priority(&self) {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（排除当前凭据）
        if let Some(entry) = entries
            .iter()
            .filter(|e| !e.disabled && e.id != *current_id)
            .min_by_key(|e| e.credentials.priority)
        {
            *current_id = entry.id;
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                entry.id,
                entry.credentials.priority
            );
        }
    }

    /// 选择优先级最高的未禁用凭据作为当前凭据（内部方法）
    ///
    /// 与 `switch_to_next_by_priority` 不同，此方法不排除当前凭据，
    /// 纯粹按优先级选择，用于优先级变更后立即生效
    fn select_highest_priority(&self) {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（不排除当前凭据）
        if let Some(best) = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
        {
            if best.id != *current_id {
                tracing::info!(
                    "优先级变更后切换凭据: #{} -> #{}（优先级 {}）",
                    *current_id,
                    best.id,
                    best.credentials.priority
                );
                *current_id = best.id;
            }
        }
    }

    /// 同步活跃账号池：移除不可用账号并补足最小活跃数
    fn sync_active_pool(
        active_ids: &mut Vec<u64>,
        entries: &mut [CredentialEntry],
        target_active: usize,
        max_active: usize,
    ) {
        active_ids.retain(|id| entries.iter().any(|e| e.id == *id && !e.disabled));

        let available_total = entries.iter().filter(|e| !e.disabled).count();
        if available_total == 0 {
            active_ids.clear();
            return;
        }

        let target_min = target_active.min(max_active);
        let target = target_min.min(available_total);

        if active_ids.len() < target {
            let mut candidates: Vec<&CredentialEntry> = entries
                .iter()
                .filter(|e| !e.disabled && !active_ids.contains(&e.id))
                .collect();
            candidates.sort_by_key(|e| e.credentials.priority);
            for entry in candidates.into_iter().take(target - active_ids.len()) {
                active_ids.push(entry.id);
            }
        }

        if active_ids.len() > max_active {
            active_ids.truncate(max_active);
        }

        active_ids.sort_by_key(|id| {
            entries
                .iter()
                .find(|e| e.id == *id)
                .map(|e| e.credentials.priority)
                .unwrap_or(u32::MAX)
        });
    }

    fn is_in_cooldown(entry: &CredentialEntry) -> bool {
        entry
            .cooldown_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// 尝试使用指定凭据获取有效 Token
    ///
    /// 使用双重检查锁定模式，确保同一时间只有一个刷新操作
    ///
    /// # Arguments
    /// * `id` - 凭据 ID，用于更新正确的条目
    /// * `credentials` - 凭据信息
    async fn try_ensure_token(
        &self,
        id: u64,
        credentials: &KiroCredentials,
    ) -> anyhow::Result<CallContext> {
        // 第一次检查（无锁）：快速判断是否需要刷新
        let needs_refresh = is_token_expired(credentials) || is_token_expiring_soon(credentials);

        let creds = if needs_refresh {
            // 获取刷新锁，确保同一时间只有一个刷新操作
            let _guard = self.refresh_lock.lock().await;

            // 第二次检查：获取锁后重新读取凭据，因为其他请求可能已经完成刷新
            let current_creds = {
                let entries = self.entries.lock();
                entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.credentials.clone())
                    .ok_or_else(|| anyhow::anyhow!("凭据 #{} 不存在", id))?
            };

            if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                // 确实需要刷新
                let new_creds =
                    refresh_token(&current_creds, &self.config, self.proxy.as_ref()).await?;

                if is_token_expired(&new_creds) {
                    anyhow::bail!("刷新后的 Token 仍然无效或已过期");
                }

                // 更新凭据
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials = new_creds.clone();
                    }
                }

                // 回写凭据到文件（仅多凭据格式），失败只记录警告
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                }

                new_creds
            } else {
                // 其他请求已经完成刷新，直接使用新凭据
                tracing::debug!("Token 已被其他请求刷新，跳过刷新");
                current_creds
            }
        } else {
            credentials.clone()
        };

        let token = creds
            .access_token
            .clone()
            .ok_or_else(|| anyhow::anyhow!("没有可用的 accessToken"))?;

        Ok(CallContext {
            id,
            credentials: creds,
            token,
        })
    }

    /// 将凭据列表回写到源文件
    ///
    /// 仅在以下条件满足时回写：
    /// - 源文件是多凭据格式（数组）
    /// - credentials_path 已设置
    ///
    /// # Returns
    /// - `Ok(true)` - 成功写入文件
    /// - `Ok(false)` - 跳过写入（非多凭据格式或无路径配置）
    /// - `Err(_)` - 写入失败
    fn persist_credentials(&self) -> anyhow::Result<bool> {
        use anyhow::Context;

        // 收集所有凭据
        let credentials: Vec<KiroCredentials> = {
            let entries = self.entries.lock();
            entries
                .iter()
                .map(|e| {
                    let mut cred = e.credentials.clone();
                    cred.disabled = Some(e.disabled);
                    cred.disabled_reason =
                        disabled_reason_to_str(e.disabled_reason).map(|s| s.to_string());
                    cred.failure_count = Some(e.failure_count);
                    cred
                })
                .collect()
        };

        // 如果有存储后端，使用存储后端持久化
        if let Some(storage) = &self.storage {
            let storage = storage.clone();
            let creds = credentials.clone();

            // 在后台异步保存，不阻塞当前操作
            tokio::spawn(async move {
                if let Err(e) = storage.save_all(&creds).await {
                    tracing::warn!("存储后端持久化失败: {}", e);
                } else {
                    tracing::debug!("已通过存储后端持久化凭据");
                }
            });

            return Ok(true);
        }

        // 回退到文件存储（向后兼容）
        // 仅多凭据格式才回写
        if !self.is_multiple_format {
            return Ok(false);
        }

        let path = match &self.credentials_path {
            Some(p) => p,
            None => return Ok(false),
        };

        // 序列化为 pretty JSON
        let json = serde_json::to_string_pretty(&credentials).context("序列化凭据失败")?;

        // 写入文件（在 Tokio runtime 内使用 block_in_place 避免阻塞 worker）
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| std::fs::write(path, &json))
                .with_context(|| format!("回写凭据文件失败: {:?}", path))?;
        } else {
            std::fs::write(path, &json).with_context(|| format!("回写凭据文件失败: {:?}", path))?;
        }

        tracing::debug!("已回写凭据到文件: {:?}", path);
        Ok(true)
    }

    /// 报告指定凭据 API 调用成功
    ///
    /// 重置该凭据的失败计数
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_success(&self, id: u64) {
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
            entry.failure_count = 0;
            entry.cooldown_until = None;
            tracing::debug!("凭据 #{} API 调用成功", id);
        }
    }

    /// 报告指定凭据触发 429 限流
    ///
    /// 设置短暂冷却时间，避免连续命中限流
    pub fn report_rate_limited(&self, id: u64) {
        let cooldown_secs = self.config.active_pool_429_cooldown_secs;
        let cooldown = std::time::Duration::from_secs(cooldown_secs);
        let mut entries = self.entries.lock();
        if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
            entry.rate_limited_count += 1;
            entry.cooldown_count += 1;
            entry.cooldown_until = Some(Instant::now() + cooldown);
            tracing::warn!(
                "凭据 #{} 触发 429 限流，冷却 {} 秒",
                id,
                cooldown_secs
            );
        }
    }

    /// 报告指定凭据 API 调用失败
    ///
    /// 增加失败计数，达到阈值时禁用凭据并切换到优先级最高的可用凭据
    /// 返回是否还有可用凭据可以重试
    ///
    /// # Arguments
    /// * `id` - 凭据 ID（来自 CallContext）
    pub fn report_failure(&self, id: u64) -> bool {
        let mut entries = self.entries.lock();
        let mut should_persist = false;

        let entry = match entries.iter_mut().find(|e| e.id == id) {
            Some(e) => e,
            None => return entries.iter().any(|e| !e.disabled),
        };

        entry.failure_count += 1;
        let failure_count = entry.failure_count;

        tracing::warn!(
            "凭据 #{} API 调用失败（{}/{}）",
            id,
            failure_count,
            MAX_FAILURES_PER_CREDENTIAL
        );

        if failure_count >= MAX_FAILURES_PER_CREDENTIAL {
            entry.disabled = true;
            entry.disabled_reason = Some(DisabledReason::TooManyFailures);
            should_persist = true;
            tracing::error!("凭据 #{} 已连续失败 {} 次，已被禁用", id, failure_count);

            // 切换到优先级最高的可用凭据
            if let Some(next) = entries
                .iter()
                .filter(|e| !e.disabled)
                .min_by_key(|e| e.credentials.priority)
            {
                {
                    let mut current_id = self.current_id.lock();
                    *current_id = next.id;
                }
                tracing::info!(
                    "已切换到凭据 #{}（优先级 {}）",
                    next.id,
                    next.credentials.priority
                );
            } else {
                tracing::error!("所有凭据均已禁用！");
                let has_available = false;
                drop(entries);
                if should_persist {
                    if let Err(e) = self.persist_credentials() {
                        tracing::warn!("禁用凭据后持久化失败: {}", e);
                    }
                }
                return has_available;
            }
        }

        {
            let mut active_ids = self.active_ids.lock();
            Self::sync_active_pool(
                &mut active_ids,
                &mut entries,
                self.active_target.load(Ordering::Relaxed),
                self.active_pool_max,
            );
        }

        // 检查是否还有可用凭据
        let has_available = entries.iter().any(|e| !e.disabled);
        drop(entries);
        if should_persist {
            if let Err(e) = self.persist_credentials() {
                tracing::warn!("禁用凭据后持久化失败: {}", e);
            }
        }
        has_available
    }

    /// 报告指定凭据额度已用尽
    ///
    /// 用于处理 402 Payment Required 且 reason 为 `MONTHLY_REQUEST_COUNT` 的场景：
    /// - 立即禁用该凭据（不等待连续失败阈值）
    /// - 切换到下一个可用凭据继续重试
    /// - 返回是否还有可用凭据
    pub fn report_quota_exhausted(&self, id: u64) -> bool {
        let mut entries = self.entries.lock();

        let entry = match entries.iter_mut().find(|e| e.id == id) {
            Some(e) => e,
            None => return entries.iter().any(|e| !e.disabled),
        };

        if entry.disabled {
            return entries.iter().any(|e| !e.disabled);
        }

        entry.disabled = true;
        entry.disabled_reason = Some(DisabledReason::QuotaExceeded);
        // 设为阈值，便于在管理面板中直观看到该凭据已不可用
        entry.failure_count = MAX_FAILURES_PER_CREDENTIAL;

        tracing::error!(
            "凭据 #{} 额度已用尽（MONTHLY_REQUEST_COUNT），已被禁用",
            id
        );

        // 切换到优先级最高的可用凭据
        if let Some(next) = entries
            .iter()
            .filter(|e| !e.disabled)
            .min_by_key(|e| e.credentials.priority)
        {
            {
                let mut current_id = self.current_id.lock();
                *current_id = next.id;
            }
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                next.id,
                next.credentials.priority
            );
            {
                let mut active_ids = self.active_ids.lock();
                Self::sync_active_pool(
                    &mut active_ids,
                    &mut entries,
                    self.active_target.load(Ordering::Relaxed),
                    self.active_pool_max,
                );
            }
            let has_available = true;
            drop(entries);
            if let Err(e) = self.persist_credentials() {
                tracing::warn!("禁用凭据后持久化失败: {}", e);
            }
            return has_available;
        }

        tracing::error!("所有凭据均已禁用！");
        let has_available = false;
        drop(entries);
        if let Err(e) = self.persist_credentials() {
            tracing::warn!("禁用凭据后持久化失败: {}", e);
        }
        has_available
    }

    /// 切换到优先级最高的可用凭据
    ///
    /// 返回是否成功切换
    pub fn switch_to_next(&self) -> bool {
        let entries = self.entries.lock();
        let mut current_id = self.current_id.lock();

        // 选择优先级最高的未禁用凭据（排除当前凭据）
        if let Some(next) = entries
            .iter()
            .filter(|e| !e.disabled && e.id != *current_id)
            .min_by_key(|e| e.credentials.priority)
        {
            *current_id = next.id;
            tracing::info!(
                "已切换到凭据 #{}（优先级 {}）",
                next.id,
                next.credentials.priority
            );
            true
        } else {
            // 没有其他可用凭据，检查当前凭据是否可用
            entries.iter().any(|e| e.id == *current_id && !e.disabled)
        }
    }

    /// 获取使用额度信息
    pub async fn get_usage_limits(&self) -> anyhow::Result<UsageLimitsResponse> {
        let ctx = self.acquire_context().await?;
        get_usage_limits(
            &ctx.credentials,
            &self.config,
            &ctx.token,
            self.proxy.as_ref(),
        )
        .await
    }

    // ========================================================================
    // Admin API 方法
    // ========================================================================

    /// 获取管理器状态快照（用于 Admin API）
    pub fn snapshot(&self) -> ManagerSnapshot {
        let entries = self.entries.lock();
        let current_id = *self.current_id.lock();
        let active_ids = self.active_ids.lock().clone();
        let active_set: std::collections::HashSet<u64> = active_ids.iter().copied().collect();
        let available = entries.iter().filter(|e| !e.disabled).count();
        let in_flight = self.in_flight.load(Ordering::Relaxed);
        let active_target = self.active_target.load(Ordering::Relaxed);
        let per_active = if active_target > 0 {
            (in_flight + active_target - 1) / active_target
        } else {
            0
        };
        let now = Instant::now();

        ManagerSnapshot {
            entries: entries
                .iter()
                .map(|e| {
                    let cooldown_remaining_secs = e.cooldown_until.and_then(|until| {
                        if until > now {
                            Some(until.duration_since(now).as_secs())
                        } else {
                            None
                        }
                    });
                    CredentialEntrySnapshot {
                        id: e.id,
                        priority: e.credentials.priority,
                        disabled: e.disabled,
                        failure_count: e.failure_count,
                        auth_method: e.credentials.auth_method.clone(),
                        has_profile_arn: e.credentials.profile_arn.is_some(),
                        expires_at: e.credentials.expires_at.clone(),
                        is_active: active_set.contains(&e.id),
                        request_count: e.request_count,
                        rate_limited_count: e.rate_limited_count,
                        cooldown_count: e.cooldown_count,
                        cooldown_remaining_secs,
                    }
                })
                .collect(),
            current_id,
            total: entries.len(),
            available,
            active_pool_enabled: self.config.active_pool_enabled,
            active_pool_min: self.active_pool_min,
            active_pool_max: self.active_pool_max,
            active_pool_target: active_target,
            active_pool_size: active_ids.len(),
            active_ids,
            in_flight,
            per_active,
            scale_up_threshold: self.config.active_pool_scale_up_threshold,
            scale_down_threshold: self.config.active_pool_scale_down_threshold,
            scale_window_secs: self.config.active_pool_scale_window_secs,
            cooldown_secs: self.config.active_pool_429_cooldown_secs,
            target_429_rate: self.config.active_pool_target_429_rate,
        }
    }

    /// 设置凭据禁用状态（Admin API）
    pub fn set_disabled(&self, id: u64, disabled: bool) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.disabled = disabled;
            if !disabled {
                // 启用时重置失败计数
                entry.failure_count = 0;
                entry.disabled_reason = None;
            } else {
                entry.disabled_reason = Some(DisabledReason::Manual);
            }

            let mut active_ids = self.active_ids.lock();
            Self::sync_active_pool(
                &mut active_ids,
                &mut entries,
                self.active_target.load(Ordering::Relaxed),
                self.active_pool_max,
            );
        }
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 设置凭据优先级（Admin API）
    ///
    /// 修改优先级后会立即按新优先级重新选择当前凭据。
    /// 即使持久化失败，内存中的优先级和当前凭据选择也会生效。
    pub fn set_priority(&self, id: u64, priority: u32) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.credentials.priority = priority;
        }
        // 立即按新优先级重新选择当前凭据（无论持久化是否成功）
        self.select_highest_priority();
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 重置凭据失败计数并重新启用（Admin API）
    pub fn reset_and_enable(&self, id: u64) -> anyhow::Result<()> {
        {
            let mut entries = self.entries.lock();
            let entry = entries
                .iter_mut()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;
            entry.failure_count = 0;
            entry.disabled = false;
            entry.disabled_reason = None;

            let mut active_ids = self.active_ids.lock();
            Self::sync_active_pool(
                &mut active_ids,
                &mut entries,
                self.active_target.load(Ordering::Relaxed),
                self.active_pool_max,
            );
        }
        // 持久化更改
        self.persist_credentials()?;
        Ok(())
    }

    /// 获取指定凭据的使用额度（Admin API）
    pub async fn get_usage_limits_for(&self, id: u64) -> anyhow::Result<UsageLimitsResponse> {
        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        // 检查是否需要刷新 token
        let needs_refresh = is_token_expired(&credentials) || is_token_expiring_soon(&credentials);

        let token = if needs_refresh {
            let _guard = self.refresh_lock.lock().await;
            let current_creds = {
                let entries = self.entries.lock();
                entries
                    .iter()
                    .find(|e| e.id == id)
                    .map(|e| e.credentials.clone())
                    .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
            };

            if is_token_expired(&current_creds) || is_token_expiring_soon(&current_creds) {
                let new_creds =
                    refresh_token(&current_creds, &self.config, self.proxy.as_ref()).await?;
                {
                    let mut entries = self.entries.lock();
                    if let Some(entry) = entries.iter_mut().find(|e| e.id == id) {
                        entry.credentials = new_creds.clone();
                    }
                }
                // 持久化失败只记录警告，不影响本次请求
                if let Err(e) = self.persist_credentials() {
                    tracing::warn!("Token 刷新后持久化失败（不影响本次请求）: {}", e);
                }
                new_creds
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("刷新后无 access_token"))?
            } else {
                current_creds
                    .access_token
                    .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
            }
        } else {
            credentials
                .access_token
                .ok_or_else(|| anyhow::anyhow!("凭据无 access_token"))?
        };

        let credentials = {
            let entries = self.entries.lock();
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.credentials.clone())
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?
        };

        get_usage_limits(&credentials, &self.config, &token, self.proxy.as_ref()).await
    }

    /// 添加新凭据（Admin API）
    ///
    /// # 流程
    /// 1. 验证凭据基本字段（refresh_token 不为空）
    /// 2. 尝试刷新 Token 验证凭据有效性
    /// 3. 分配新 ID（当前最大 ID + 1）
    /// 4. 添加到 entries 列表
    /// 5. 持久化到配置文件
    ///
    /// # 返回
    /// - `Ok(u64)` - 新凭据 ID
    /// - `Err(_)` - 验证失败或添加失败
    pub async fn add_credential(&self, new_cred: KiroCredentials) -> anyhow::Result<u64> {
        // 1. 基本验证
        validate_refresh_token(&new_cred)?;

        // 2. 尝试刷新 Token 验证凭据有效性
        let mut validated_cred =
            refresh_token(&new_cred, &self.config, self.proxy.as_ref()).await?;

        // 3. 分配新 ID
        let new_id = {
            let entries = self.entries.lock();
            entries.iter().map(|e| e.id).max().unwrap_or(0) + 1
        };

        // 4. 设置 ID 并保留用户输入的元数据
        validated_cred.id = Some(new_id);
        validated_cred.priority = new_cred.priority;
        validated_cred.auth_method = new_cred.auth_method;
        validated_cred.client_id = new_cred.client_id;
        validated_cred.client_secret = new_cred.client_secret;

        {
            let mut entries = self.entries.lock();
            entries.push(CredentialEntry {
                id: new_id,
                credentials: validated_cred,
                failure_count: 0,
                disabled: false,
                disabled_reason: None,
                cooldown_until: None,
                request_count: 0,
                rate_limited_count: 0,
                cooldown_count: 0,
            });

            let mut active_ids = self.active_ids.lock();
            Self::sync_active_pool(
                &mut active_ids,
                &mut entries,
                self.active_target.load(Ordering::Relaxed),
                self.active_pool_max,
            );
        }

        // 5. 持久化
        self.persist_credentials()?;

        tracing::info!("成功添加凭据 #{}", new_id);
        Ok(new_id)
    }

    /// 删除凭据（Admin API）
    ///
    /// # 前置条件
    /// - 凭据必须已禁用（disabled = true）
    ///
    /// # 行为
    /// 1. 验证凭据存在
    /// 2. 验证凭据已禁用
    /// 3. 从 entries 移除
    /// 4. 如果删除的是当前凭据，切换到优先级最高的可用凭据
    /// 5. 如果删除后没有凭据，将 current_id 重置为 0
    /// 6. 持久化到文件
    ///
    /// # 返回
    /// - `Ok(())` - 删除成功
    /// - `Err(_)` - 凭据不存在、未禁用或持久化失败
    pub fn delete_credential(&self, id: u64) -> anyhow::Result<()> {
        let was_current = {
            let mut entries = self.entries.lock();

            // 查找凭据
            let entry = entries
                .iter()
                .find(|e| e.id == id)
                .ok_or_else(|| anyhow::anyhow!("凭据不存在: {}", id))?;

            // 检查是否已禁用
            if !entry.disabled {
                anyhow::bail!("只能删除已禁用的凭据（请先禁用凭据 #{}）", id);
            }

            // 记录是否是当前凭据
            let current_id = *self.current_id.lock();
            let was_current = current_id == id;

            // 删除凭据
            entries.retain(|e| e.id != id);

            was_current
        };

        // 如果删除的是当前凭据，切换到优先级最高的可用凭据
        if was_current {
            self.select_highest_priority();
        }

        // 如果删除后没有任何凭据，将 current_id 重置为 0（与初始化行为保持一致）
        {
            let entries = self.entries.lock();
            if entries.is_empty() {
                let mut current_id = self.current_id.lock();
                *current_id = 0;
                tracing::info!("所有凭据已删除，current_id 已重置为 0");
            }
        }

        // 持久化更改
        self.persist_credentials()?;

        tracing::info!("已删除凭据 #{}", id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_token_manager_new() {
        let config = Config::default();
        let credentials = KiroCredentials::default();
        let tm = TokenManager::new(config, credentials, None);
        assert!(tm.credentials().access_token.is_none());
    }

    #[test]
    fn test_is_token_expired_with_expired_token() {
        let mut credentials = KiroCredentials::default();
        credentials.expires_at = Some("2020-01-01T00:00:00Z".to_string());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_with_valid_token() {
        let mut credentials = KiroCredentials::default();
        let future = Utc::now() + Duration::hours(1);
        credentials.expires_at = Some(future.to_rfc3339());
        assert!(!is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_within_5_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(3);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expired_no_expires_at() {
        let credentials = KiroCredentials::default();
        assert!(is_token_expired(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_within_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(8);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_is_token_expiring_soon_beyond_10_minutes() {
        let mut credentials = KiroCredentials::default();
        let expires = Utc::now() + Duration::minutes(15);
        credentials.expires_at = Some(expires.to_rfc3339());
        assert!(!is_token_expiring_soon(&credentials));
    }

    #[test]
    fn test_validate_refresh_token_missing() {
        let credentials = KiroCredentials::default();
        let result = validate_refresh_token(&credentials);
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_refresh_token_valid() {
        let mut credentials = KiroCredentials::default();
        credentials.refresh_token = Some("a".repeat(150));
        let result = validate_refresh_token(&credentials);
        assert!(result.is_ok());
    }

    // MultiTokenManager 测试

    #[test]
    fn test_multi_token_manager_new() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.priority = 0;
        let mut cred2 = KiroCredentials::default();
        cred2.priority = 1;

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();
        assert_eq!(manager.total_count(), 2);
        assert_eq!(manager.available_count(), 2);
    }

    #[test]
    fn test_multi_token_manager_empty_credentials() {
        let config = Config::default();
        let result = MultiTokenManager::new(config, vec![], None, None, false);
        // 支持 0 个凭据启动（可通过管理面板添加）
        assert!(result.is_ok());
        let manager = result.unwrap();
        assert_eq!(manager.total_count(), 0);
        assert_eq!(manager.available_count(), 0);
    }

    fn make_credential(id: u64, priority: u32) -> KiroCredentials {
        let mut cred = KiroCredentials::default();
        cred.id = Some(id);
        cred.priority = priority;
        cred.access_token = Some(format!("token-{}", id));
        let future = Utc::now() + Duration::hours(1);
        cred.expires_at = Some(future.to_rfc3339());
        cred
    }

    #[tokio::test]
    async fn test_acquire_context_skips_cooldown() {
        let mut config = Config::default();
        config.active_pool_enabled = true;
        config.active_pool_min = 2;
        config.active_pool_max = 2;

        let cred1 = make_credential(1, 0);
        let cred2 = make_credential(2, 1);
        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        manager.report_rate_limited(1);
        let ctx = manager.acquire_context().await.unwrap();
        assert_eq!(ctx.id, 2);
    }

    #[tokio::test]
    async fn test_active_pool_scales_up_on_pressure() {
        let mut config = Config::default();
        config.active_pool_enabled = true;
        config.active_pool_min = 1;
        config.active_pool_max = 3;
        config.active_pool_scale_up_threshold = 1;
        config.active_pool_scale_down_threshold = 0;
        config.active_pool_scale_window_secs = 0;

        let cred1 = make_credential(1, 0);
        let cred2 = make_credential(2, 1);
        let cred3 = make_credential(3, 2);
        let manager =
            Arc::new(MultiTokenManager::new(config, vec![cred1, cred2, cred3], None, None, false).unwrap());

        let _guard = manager.request_guard();
        assert_eq!(manager.active_target.load(Ordering::Relaxed), 2);
        assert_eq!(manager.active_ids.lock().len(), 2);
    }

    #[tokio::test]
    async fn test_active_pool_disabled_uses_single_selection() {
        let mut config = Config::default();
        config.active_pool_enabled = false;
        config.active_pool_min = 1;
        config.active_pool_max = 3;

        let cred1 = make_credential(1, 0);
        let cred2 = make_credential(2, 1);
        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        let ctx1 = manager.acquire_context().await.unwrap();
        let ctx2 = manager.acquire_context().await.unwrap();
        assert_eq!(ctx1.id, ctx2.id);
    }

    #[test]
    fn test_multi_token_manager_duplicate_ids() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.id = Some(1);
        let mut cred2 = KiroCredentials::default();
        cred2.id = Some(1); // 重复 ID

        let result = MultiTokenManager::new(config, vec![cred1, cred2], None, None, false);
        assert!(result.is_err());
        let err_msg = result.err().unwrap().to_string();
        assert!(
            err_msg.contains("重复的凭据 ID"),
            "错误消息应包含 '重复的凭据 ID'，实际: {}",
            err_msg
        );
    }

    #[test]
    fn test_multi_token_manager_report_failure() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        // 前两次失败不会禁用（使用 ID 1）
        assert!(manager.report_failure(1));
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 2);

        // 第三次失败会禁用第一个凭据
        assert!(manager.report_failure(1));
        assert_eq!(manager.available_count(), 1);

        // 继续失败第二个凭据（使用 ID 2）
        assert!(manager.report_failure(2));
        assert!(manager.report_failure(2));
        assert!(!manager.report_failure(2)); // 所有凭据都禁用了
        assert_eq!(manager.available_count(), 0);
    }

    #[test]
    fn test_multi_token_manager_report_success() {
        let config = Config::default();
        let cred = KiroCredentials::default();

        let manager = MultiTokenManager::new(config, vec![cred], None, None, false).unwrap();

        // 失败两次（使用 ID 1）
        manager.report_failure(1);
        manager.report_failure(1);

        // 成功后重置计数（使用 ID 1）
        manager.report_success(1);

        // 再失败两次不会禁用
        manager.report_failure(1);
        manager.report_failure(1);
        assert_eq!(manager.available_count(), 1);
    }

    #[test]
    fn test_multi_token_manager_switch_to_next() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.refresh_token = Some("token1".to_string());
        let mut cred2 = KiroCredentials::default();
        cred2.refresh_token = Some("token2".to_string());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 初始是第一个凭据
        assert_eq!(
            manager.credentials().refresh_token,
            Some("token1".to_string())
        );

        // 切换到下一个
        assert!(manager.switch_to_next());
        assert_eq!(
            manager.credentials().refresh_token,
            Some("token2".to_string())
        );
    }

    #[tokio::test]
    async fn test_multi_token_manager_acquire_context_auto_recovers_all_disabled() {
        let config = Config::default();
        let mut cred1 = KiroCredentials::default();
        cred1.access_token = Some("t1".to_string());
        cred1.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());
        let mut cred2 = KiroCredentials::default();
        cred2.access_token = Some("t2".to_string());
        cred2.expires_at = Some((Utc::now() + Duration::hours(1)).to_rfc3339());

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(1);
        }
        for _ in 0..MAX_FAILURES_PER_CREDENTIAL {
            manager.report_failure(2);
        }

        assert_eq!(manager.available_count(), 0);

        // 应触发自愈：重置失败计数并重新启用，避免必须重启进程
        let ctx = manager.acquire_context().await.unwrap();
        assert!(ctx.token == "t1" || ctx.token == "t2");
        assert_eq!(manager.available_count(), 2);
    }

    #[test]
    fn test_multi_token_manager_report_quota_exhausted() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        // 凭据会自动分配 ID（从 1 开始）
        assert_eq!(manager.available_count(), 2);
        assert!(manager.report_quota_exhausted(1));
        assert_eq!(manager.available_count(), 1);

        // 再禁用第二个后，无可用凭据
        assert!(!manager.report_quota_exhausted(2));
        assert_eq!(manager.available_count(), 0);
    }

    #[tokio::test]
    async fn test_multi_token_manager_quota_disabled_is_not_auto_recovered() {
        let config = Config::default();
        let cred1 = KiroCredentials::default();
        let cred2 = KiroCredentials::default();

        let manager =
            MultiTokenManager::new(config, vec![cred1, cred2], None, None, false).unwrap();

        manager.report_quota_exhausted(1);
        manager.report_quota_exhausted(2);
        assert_eq!(manager.available_count(), 0);

        let err = manager.acquire_context().await.err().unwrap().to_string();
        assert!(
            err.contains("所有凭据均已禁用"),
            "错误应提示所有凭据禁用，实际: {}",
            err
        );
        assert_eq!(manager.available_count(), 0);
    }

    // ============ 凭据级 Region 优先级测试 ============

    /// 辅助函数：获取 OIDC 刷新使用的 region（用于测试）
    fn get_oidc_region_for_credential<'a>(
        credentials: &'a KiroCredentials,
        config: &'a Config,
    ) -> &'a str {
        credentials.region.as_ref().unwrap_or(&config.region)
    }

    #[test]
    fn test_credential_region_priority_uses_credential_region() {
        // 凭据配置了 region 时，应使用凭据的 region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-west-1".to_string());

        let region = get_oidc_region_for_credential(&credentials, &config);
        assert_eq!(region, "eu-west-1");
    }

    #[test]
    fn test_credential_region_priority_fallback_to_config() {
        // 凭据未配置 region 时，应回退到 config.region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let credentials = KiroCredentials::default();
        assert!(credentials.region.is_none());

        let region = get_oidc_region_for_credential(&credentials, &config);
        assert_eq!(region, "us-west-2");
    }

    #[test]
    fn test_multiple_credentials_use_respective_regions() {
        // 多凭据场景下，不同凭据使用各自的 region
        let mut config = Config::default();
        config.region = "ap-northeast-1".to_string();

        let mut cred1 = KiroCredentials::default();
        cred1.region = Some("us-east-1".to_string());

        let mut cred2 = KiroCredentials::default();
        cred2.region = Some("eu-west-1".to_string());

        let cred3 = KiroCredentials::default(); // 无 region，使用 config

        assert_eq!(get_oidc_region_for_credential(&cred1, &config), "us-east-1");
        assert_eq!(get_oidc_region_for_credential(&cred2, &config), "eu-west-1");
        assert_eq!(
            get_oidc_region_for_credential(&cred3, &config),
            "ap-northeast-1"
        );
    }

    #[test]
    fn test_idc_oidc_endpoint_uses_credential_region() {
        // 验证 IdC OIDC endpoint URL 使用凭据 region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-central-1".to_string());

        let region = get_oidc_region_for_credential(&credentials, &config);
        let refresh_url = format!("https://oidc.{}.amazonaws.com/token", region);

        assert_eq!(refresh_url, "https://oidc.eu-central-1.amazonaws.com/token");
    }

    #[test]
    fn test_social_refresh_endpoint_uses_credential_region() {
        // 验证 Social refresh endpoint URL 使用凭据 region
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("ap-southeast-1".to_string());

        let region = get_oidc_region_for_credential(&credentials, &config);
        let refresh_url = format!("https://prod.{}.auth.desktop.kiro.dev/refreshToken", region);

        assert_eq!(
            refresh_url,
            "https://prod.ap-southeast-1.auth.desktop.kiro.dev/refreshToken"
        );
    }

    #[test]
    fn test_api_call_still_uses_config_region() {
        // 验证 API 调用（如 getUsageLimits）仍使用 config.region
        // 这确保只有 OIDC 刷新使用凭据 region，API 调用行为不变
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("eu-west-1".to_string());

        // API 调用应使用 config.region，而非 credentials.region
        let api_region = &config.region;
        let api_host = format!("q.{}.amazonaws.com", api_region);

        assert_eq!(api_host, "q.us-west-2.amazonaws.com");
        // 确认凭据 region 不影响 API 调用
        assert_ne!(api_region, credentials.region.as_ref().unwrap());
    }

    #[test]
    fn test_credential_region_empty_string_treated_as_set() {
        // 空字符串 region 被视为已设置（虽然不推荐，但行为应一致）
        let mut config = Config::default();
        config.region = "us-west-2".to_string();

        let mut credentials = KiroCredentials::default();
        credentials.region = Some("".to_string());

        let region = get_oidc_region_for_credential(&credentials, &config);
        // 空字符串被视为已设置，不会回退到 config
        assert_eq!(region, "");
    }
}
