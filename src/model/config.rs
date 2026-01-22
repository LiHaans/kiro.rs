use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::Path;

/// KNA 应用配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default = "default_host")]
    pub host: String,

    #[serde(default = "default_port")]
    pub port: u16,

    #[serde(default = "default_region")]
    pub region: String,

    #[serde(default = "default_kiro_version")]
    pub kiro_version: String,

    #[serde(default)]
    pub machine_id: Option<String>,

    #[serde(default)]
    pub api_key: Option<String>,

    #[serde(default = "default_system_version")]
    pub system_version: String,

    #[serde(default = "default_node_version")]
    pub node_version: String,

    /// 外部 count_tokens API 地址（可选）
    #[serde(default)]
    pub count_tokens_api_url: Option<String>,

    /// count_tokens API 密钥（可选）
    #[serde(default)]
    pub count_tokens_api_key: Option<String>,

    /// count_tokens API 认证类型（可选，"x-api-key" 或 "bearer"，默认 "x-api-key"）
    #[serde(default = "default_count_tokens_auth_type")]
    pub count_tokens_auth_type: String,

    /// HTTP 代理地址（可选）
    /// 支持格式: http://host:port, https://host:port, socks5://host:port
    #[serde(default)]
    pub proxy_url: Option<String>,

    /// 代理认证用户名（可选）
    #[serde(default)]
    pub proxy_username: Option<String>,

    /// 代理认证密码（可选）
    #[serde(default)]
    pub proxy_password: Option<String>,

    /// Admin API 密钥（可选，启用 Admin API 功能）
    #[serde(default)]
    pub admin_api_key: Option<String>,

    /// 凭据存储类型（可选，"file" 或 "postgres"，默认 "file"）
    #[serde(default = "default_credential_storage_type")]
    pub credential_storage_type: String,

    /// PostgreSQL 配置（当 credential_storage_type = "postgres" 时使用）
    #[serde(default)]
    pub postgres: Option<PostgresConfig>,

    /// 凭据同步间隔（秒），0 表示禁用定时同步，默认 60 秒
    #[serde(default = "default_credential_sync_interval")]
    pub credential_sync_interval_secs: u64,

    /// 活跃账号池最小值（默认 1）
    #[serde(default = "default_active_pool_min")]
    pub active_pool_min: usize,

    /// 活跃账号池最大值（默认 5）
    #[serde(default = "default_active_pool_max")]
    pub active_pool_max: usize,

    /// 是否启用活跃账号池策略
    #[serde(default = "default_active_pool_enabled")]
    pub active_pool_enabled: bool,

    /// 活跃账号池扩容阈值（单账号并发压力阈值）
    #[serde(default = "default_active_pool_scale_up_threshold")]
    pub active_pool_scale_up_threshold: usize,

    /// 活跃账号池缩容阈值（单账号并发压力阈值）
    #[serde(default = "default_active_pool_scale_down_threshold")]
    pub active_pool_scale_down_threshold: usize,

    /// 扩缩容判断窗口（秒）
    #[serde(default = "default_active_pool_scale_window_secs")]
    pub active_pool_scale_window_secs: u64,

    /// 429 冷却时间（秒）
    #[serde(default = "default_active_pool_429_cooldown_secs")]
    pub active_pool_429_cooldown_secs: u64,

    /// 目标 429 比例（用于运维观测）
    #[serde(default = "default_active_pool_target_429_rate")]
    pub active_pool_target_429_rate: f64,
}

/// PostgreSQL 配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostgresConfig {
    /// 数据库连接 URL
    /// 格式: postgres://user:password@host:port/database
    pub database_url: String,

    /// 凭据表名（默认 "kiro_credentials"）
    #[serde(default = "default_table_name")]
    pub table_name: String,

    /// 连接池最大连接数（默认 5）
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    8080
}

fn default_region() -> String {
    "us-east-1".to_string()
}

fn default_kiro_version() -> String {
    "0.8.0".to_string()
}

fn default_system_version() -> String {
    const SYSTEM_VERSIONS: &[&str] = &["darwin#24.6.0", "win32#10.0.22631"];
    SYSTEM_VERSIONS[fastrand::usize(..SYSTEM_VERSIONS.len())].to_string()
}

fn default_node_version() -> String {
    "22.21.1".to_string()
}

fn default_count_tokens_auth_type() -> String {
    "x-api-key".to_string()
}

fn default_credential_storage_type() -> String {
    "file".to_string()
}

fn default_table_name() -> String {
    "kiro_credentials".to_string()
}

fn default_max_connections() -> u32 {
    5
}

fn default_credential_sync_interval() -> u64 {
    60
}

fn default_active_pool_min() -> usize {
    1
}

fn default_active_pool_max() -> usize {
    5
}

fn default_active_pool_enabled() -> bool {
    true
}

fn default_active_pool_scale_up_threshold() -> usize {
    15
}

fn default_active_pool_scale_down_threshold() -> usize {
    5
}

fn default_active_pool_scale_window_secs() -> u64 {
    10
}

fn default_active_pool_429_cooldown_secs() -> u64 {
    60
}

fn default_active_pool_target_429_rate() -> f64 {
    0.1
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            region: default_region(),
            kiro_version: default_kiro_version(),
            machine_id: None,
            api_key: None,
            system_version: default_system_version(),
            node_version: default_node_version(),
            count_tokens_api_url: None,
            count_tokens_api_key: None,
            count_tokens_auth_type: default_count_tokens_auth_type(),
            proxy_url: None,
            proxy_username: None,
            proxy_password: None,
            admin_api_key: None,
            credential_storage_type: default_credential_storage_type(),
            postgres: None,
            credential_sync_interval_secs: default_credential_sync_interval(),
            active_pool_min: default_active_pool_min(),
            active_pool_max: default_active_pool_max(),
            active_pool_enabled: default_active_pool_enabled(),
            active_pool_scale_up_threshold: default_active_pool_scale_up_threshold(),
            active_pool_scale_down_threshold: default_active_pool_scale_down_threshold(),
            active_pool_scale_window_secs: default_active_pool_scale_window_secs(),
            active_pool_429_cooldown_secs: default_active_pool_429_cooldown_secs(),
            active_pool_target_429_rate: default_active_pool_target_429_rate(),
        }
    }
}

impl Config {
    /// 获取默认配置文件路径
    pub fn default_config_path() -> &'static str {
        "config.json"
    }

    /// 从文件加载配置，并应用环境变量覆盖
    pub fn load<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let mut config = if !path.exists() {
            // 配置文件不存在，返回默认配置
            Self::default()
        } else {
            let content = fs::read_to_string(path)?;
            serde_json::from_str(&content)?
        };

        // 应用环境变量覆盖
        config.apply_env_overrides();
        Ok(config)
    }

    /// 从环境变量覆盖配置项
    ///
    /// 支持的环境变量：
    /// - KIRO_HOST: 服务监听地址
    /// - KIRO_PORT: 服务监听端口
    /// - KIRO_REGION: AWS 区域
    /// - KIRO_VERSION: Kiro 版本
    /// - KIRO_MACHINE_ID: 机器 ID
    /// - KIRO_API_KEY: API 密钥
    /// - KIRO_SYSTEM_VERSION: 系统版本
    /// - KIRO_NODE_VERSION: Node 版本
    /// - KIRO_COUNT_TOKENS_API_URL: count_tokens API 地址
    /// - KIRO_COUNT_TOKENS_API_KEY: count_tokens API 密钥
    /// - KIRO_COUNT_TOKENS_AUTH_TYPE: count_tokens 认证类型
    /// - KIRO_PROXY_URL: HTTP 代理地址
    /// - KIRO_PROXY_USERNAME: 代理用户名
    /// - KIRO_PROXY_PASSWORD: 代理密码
    /// - KIRO_ADMIN_API_KEY: Admin API 密钥
    /// - KIRO_CREDENTIAL_STORAGE_TYPE: 凭据存储类型 (file/postgres)
    /// - KIRO_CREDENTIAL_SYNC_INTERVAL_SECS: 凭据同步间隔（秒）
    /// - KIRO_ACTIVE_POOL_MIN: 活跃账号池最小值
    /// - KIRO_ACTIVE_POOL_MAX: 活跃账号池最大值
    /// - KIRO_ACTIVE_POOL_ENABLED: 是否启用活跃账号池策略 (true/false)
    /// - KIRO_ACTIVE_POOL_SCALE_UP_THRESHOLD: 扩容阈值（单账号压力）
    /// - KIRO_ACTIVE_POOL_SCALE_DOWN_THRESHOLD: 缩容阈值（单账号压力）
    /// - KIRO_ACTIVE_POOL_SCALE_WINDOW_SECS: 扩缩容判断窗口（秒）
    /// - KIRO_ACTIVE_POOL_429_COOLDOWN_SECS: 429 冷却时间（秒）
    /// - KIRO_ACTIVE_POOL_TARGET_429_RATE: 目标 429 比例（0-1）
    /// - KIRO_POSTGRES_DATABASE_URL 或 DATABASE_URL: PostgreSQL 连接 URL
    /// - KIRO_POSTGRES_TABLE_NAME: PostgreSQL 表名
    /// - KIRO_POSTGRES_MAX_CONNECTIONS: PostgreSQL 最大连接数
    fn apply_env_overrides(&mut self) {
        // 基础配置
        if let Ok(val) = env::var("KIRO_HOST") {
            self.host = val;
        }
        if let Ok(val) = env::var("KIRO_PORT") {
            if let Ok(port) = val.parse() {
                self.port = port;
            }
        }
        if let Ok(val) = env::var("KIRO_REGION") {
            self.region = val;
        }
        if let Ok(val) = env::var("KIRO_VERSION") {
            self.kiro_version = val;
        }
        if let Ok(val) = env::var("KIRO_MACHINE_ID") {
            self.machine_id = Some(val);
        }
        if let Ok(val) = env::var("KIRO_API_KEY") {
            self.api_key = Some(val);
        }
        if let Ok(val) = env::var("KIRO_SYSTEM_VERSION") {
            self.system_version = val;
        }
        if let Ok(val) = env::var("KIRO_NODE_VERSION") {
            self.node_version = val;
        }

        // count_tokens 配置
        if let Ok(val) = env::var("KIRO_COUNT_TOKENS_API_URL") {
            self.count_tokens_api_url = Some(val);
        }
        if let Ok(val) = env::var("KIRO_COUNT_TOKENS_API_KEY") {
            self.count_tokens_api_key = Some(val);
        }
        if let Ok(val) = env::var("KIRO_COUNT_TOKENS_AUTH_TYPE") {
            self.count_tokens_auth_type = val;
        }

        // 代理配置
        if let Ok(val) = env::var("KIRO_PROXY_URL") {
            self.proxy_url = Some(val);
        }
        if let Ok(val) = env::var("KIRO_PROXY_USERNAME") {
            self.proxy_username = Some(val);
        }
        if let Ok(val) = env::var("KIRO_PROXY_PASSWORD") {
            self.proxy_password = Some(val);
        }

        // Admin API 配置
        if let Ok(val) = env::var("KIRO_ADMIN_API_KEY") {
            self.admin_api_key = Some(val);
        }

        // 凭据存储配置
        if let Ok(val) = env::var("KIRO_CREDENTIAL_STORAGE_TYPE") {
            self.credential_storage_type = val;
        }
        if let Ok(val) = env::var("KIRO_CREDENTIAL_SYNC_INTERVAL_SECS") {
            if let Ok(secs) = val.parse() {
                self.credential_sync_interval_secs = secs;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_MIN") {
            if let Ok(min) = val.parse() {
                self.active_pool_min = min;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_MAX") {
            if let Ok(max) = val.parse() {
                self.active_pool_max = max;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_ENABLED") {
            if let Ok(enabled) = val.parse() {
                self.active_pool_enabled = enabled;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_SCALE_UP_THRESHOLD") {
            if let Ok(threshold) = val.parse() {
                self.active_pool_scale_up_threshold = threshold;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_SCALE_DOWN_THRESHOLD") {
            if let Ok(threshold) = val.parse() {
                self.active_pool_scale_down_threshold = threshold;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_SCALE_WINDOW_SECS") {
            if let Ok(secs) = val.parse() {
                self.active_pool_scale_window_secs = secs;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_429_COOLDOWN_SECS") {
            if let Ok(secs) = val.parse() {
                self.active_pool_429_cooldown_secs = secs;
            }
        }
        if let Ok(val) = env::var("KIRO_ACTIVE_POOL_TARGET_429_RATE") {
            if let Ok(rate) = val.parse() {
                self.active_pool_target_429_rate = rate;
            }
        }

        // PostgreSQL 配置（优先使用 KIRO_POSTGRES_DATABASE_URL，其次 DATABASE_URL）
        let pg_url = env::var("KIRO_POSTGRES_DATABASE_URL")
            .or_else(|_| env::var("DATABASE_URL"))
            .ok();
        let pg_table = env::var("KIRO_POSTGRES_TABLE_NAME").ok();
        let pg_max_conn = env::var("KIRO_POSTGRES_MAX_CONNECTIONS")
            .ok()
            .and_then(|v| v.parse().ok());

        // 如果有任何 PostgreSQL 环境变量，确保 postgres 配置存在
        if pg_url.is_some() || pg_table.is_some() || pg_max_conn.is_some() {
            let pg = self.postgres.get_or_insert_with(|| PostgresConfig {
                database_url: String::new(),
                table_name: default_table_name(),
                max_connections: default_max_connections(),
            });

            if let Some(url) = pg_url {
                pg.database_url = url;
            }
            if let Some(table) = pg_table {
                pg.table_name = table;
            }
            if let Some(max_conn) = pg_max_conn {
                pg.max_connections = max_conn;
            }
        }
    }
}
