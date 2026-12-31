//! 配置加载 + bot token 解析。
//!
//! 安全规则：token 只从「环境变量 / 0600 token 文件」读取，`bot_token` 仅作临时调试；
//! 任何日志/错误信息都不包含 token（Telegram API 的 URL 里带 token，本模块不打 URL）。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

fn default_token_env() -> String {
    "BOLLOON_TELEGRAM_TOKEN".to_string()
}

pub fn default_token_env_name() -> &'static str {
    "BOLLOON_TELEGRAM_TOKEN"
}

fn default_telegram_api() -> String {
    "https://api.telegram.org".to_string()
}

fn default_poll_timeout() -> u64 {
    30
}

fn default_local_api() -> String {
    "http://127.0.0.1:54188".to_string()
}

fn default_request_timeout() -> u64 {
    120
}

fn default_state_file() -> String {
    "~/.bolloon/gateway/state.json".to_string()
}

fn default_max_reply_chars() -> usize {
    3800
}

fn default_typing_interval() -> u64 {
    4
}

fn default_true() -> bool {
    true
}

fn default_qq_token_env() -> String {
    "QQ_BOT_TOKEN".to_string()
}

fn default_qq_api() -> String {
    "https://api.sgroup.qq.com".to_string()
}

fn default_qq_gateway() -> String {
    "wss://api.sgroup.qq.com/gateway".to_string()
}

fn default_weixin_token_env() -> String {
    "WEIXIN_TOKEN".to_string()
}

fn default_weixin_base() -> String {
    "https://ilinkai.weixin.qq.com".to_string()
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub qq: QqConfig,
    #[serde(default)]
    pub weixin: WeixinConfig,
    #[serde(default)]
    pub diap: DiapConfig,
    #[serde(default)]
    pub local: LocalConfig,
    #[serde(default)]
    pub gateway: GatewayConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_token_env")]
    pub bot_token_env: String,
    /// token 文件（建议 0600，内容一行 token）
    #[serde(default)]
    pub bot_token_file: Option<String>,
    /// 明文 token（不推荐，仅临时调试；启动会告警）
    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default = "default_telegram_api")]
    pub api_base_url: String,
    #[serde(default = "default_poll_timeout")]
    pub poll_timeout_secs: u64,
    /// 非空时只接受这些 chat id（私聊/群）
    #[serde(default)]
    pub allowed_chat_ids: Vec<i64>,
    /// 非空时只接受这些 user id
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bot_token_env: default_token_env(),
            bot_token_file: None,
            bot_token: None,
            api_base_url: default_telegram_api(),
            poll_timeout_secs: default_poll_timeout(),
            allowed_chat_ids: Vec::new(),
            allowed_user_ids: Vec::new(),
        }
    }
}

/// QQ 机器人（WebSocket 网关 + REST 发送）。token 为 app access token。
#[derive(Debug, Clone, Deserialize)]
pub struct QqConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_qq_token_env")]
    pub token_env: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default = "default_qq_api")]
    pub api_base_url: String,
    #[serde(default = "default_qq_gateway")]
    pub gateway_url: String,
    #[serde(default)]
    pub allowed_chat_ids: Vec<String>,
    #[serde(default)]
    pub allowed_user_ids: Vec<String>,
}

impl Default for QqConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            token_env: default_qq_token_env(),
            token: None,
            app_id: String::new(),
            client_secret: String::new(),
            api_base_url: default_qq_api(),
            gateway_url: default_qq_gateway(),
            allowed_chat_ids: Vec::new(),
            allowed_user_ids: Vec::new(),
        }
    }
}

/// 微信（iLink 长轮训）。token 登录后取得；sync_buf 存在 state.json 里。
#[derive(Debug, Clone, Deserialize)]
pub struct WeixinConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_weixin_token_env")]
    pub token_env: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub account_id: String,
    #[serde(default = "default_weixin_base")]
    pub base_url: String,
    #[serde(default)]
    pub allowed_chat_ids: Vec<String>,
    #[serde(default)]
    pub allowed_user_ids: Vec<String>,
    #[serde(default = "default_weixin_poll_ms")]
    pub poll_timeout_ms: u64,
}

impl Default for WeixinConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            token_env: default_weixin_token_env(),
            token: None,
            account_id: String::new(),
            base_url: default_weixin_base(),
            allowed_chat_ids: Vec::new(),
            allowed_user_ids: Vec::new(),
            poll_timeout_ms: 30_000,
        }
    }
}

fn default_weixin_poll_ms() -> u64 {
    30_000
}

#[derive(Debug, Clone, Deserialize)]
pub struct LocalConfig {
    /// bolloon web 服务地址（默认 127.0.0.1:54188）
    #[serde(default = "default_local_api")]
    pub api_url: String,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            api_url: default_local_api(),
            request_timeout_secs: default_request_timeout(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct GatewayConfig {
    /// offset / 去重 id / 会话 / 投递账本的持久化位置
    #[serde(default = "default_state_file")]
    pub state_file: String,
    /// 单条 Telegram 消息上限（Telegram 硬限 4096，留余量）
    #[serde(default = "default_max_reply_chars")]
    pub max_reply_chars: usize,
    #[serde(default = "default_typing_interval")]
    pub typing_interval_secs: u64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            state_file: default_state_file(),
            max_reply_chars: default_max_reply_chars(),
            typing_interval_secs: default_typing_interval(),
        }
    }
}

/// DIAP 原生直连（iroh）。默认关闭；启用后需要 allow_all 或白名单（fail closed）。
#[derive(Debug, Clone, Deserialize)]
pub struct DiapConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allow_all: bool,
    #[serde(default)]
    pub allowed_node_ids: Vec<String>,
    #[serde(default)]
    pub allowed_chat_ids: Vec<String>,
    #[serde(default = "default_once_timeout")]
    pub once_timeout_secs: u64,
}

fn default_once_timeout() -> u64 {
    30
}

impl Default for DiapConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_all: false,
            allowed_node_ids: Vec::new(),
            allowed_chat_ids: Vec::new(),
            once_timeout_secs: default_once_timeout(),
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.telegram.poll_timeout_secs == 0 {
            anyhow::bail!("telegram.poll_timeout_secs 不能为 0");
        }
        if self.diap.enabled
            && !self.diap.allow_all
            && self.diap.allowed_node_ids.is_empty()
            && self.diap.allowed_chat_ids.is_empty()
        {
            anyhow::bail!(
                "diap.enabled 时需要 allow_all = true，或填 allowed_node_ids / allowed_chat_ids（fail closed）"
            );
        }
        if self.local.request_timeout_secs == 0 {
            anyhow::bail!("local.request_timeout_secs 不能为 0");
        }
        if self.gateway.max_reply_chars < 200 || self.gateway.max_reply_chars > 4000 {
            anyhow::bail!(
                "gateway.max_reply_chars 应在 200..=4000（Telegram 上限 4096），当前 {}",
                self.gateway.max_reply_chars
            );
        }
        if self.telegram.api_base_url.is_empty() || self.local.api_url.is_empty() {
            anyhow::bail!("api 地址不能为空");
        }
        Ok(())
    }

    /// 解析 bot token：环境变量 > token 文件 > 明文配置（告警）
    pub fn resolve_token(&self) -> Result<String> {
        let env_name = &self.telegram.bot_token_env;
        if let Ok(raw) = std::env::var(env_name) {
            let token = raw.trim();
            if !token.is_empty() {
                return Ok(token.to_string());
            }
        }
        if let Some(path) = &self.telegram.bot_token_file {
            let path = expand_home(path);
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("读取 bot token 文件失败: {}", path.display()))?;
            let token = raw.trim();
            if !token.is_empty() {
                return Ok(token.to_string());
            }
        }
        if let Some(token) = &self.telegram.bot_token {
            let token = token.trim();
            if !token.is_empty() {
                tracing::warn!(
                    "配置里写了明文 bot_token，建议改为环境变量或 bot_token_file（0600）"
                );
                return Ok(token.to_string());
            }
        }
        Err(anyhow!(
            "未找到 Telegram bot token：设置 {} 环境变量，或配置 telegram.bot_token_file（0600 文件）",
            env_name
        ))
    }
}

pub fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

pub fn default_config_path() -> PathBuf {
    expand_home("~/.bolloon/gateway.toml")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// 默认配置：~/.bolloon/gateway.toml（不存在也能用，token 来自环境变量）
pub fn load(explicit: Option<&Path>) -> Result<Config> {
    let path = match explicit {
        Some(p) => p.to_path_buf(),
        None => default_config_path(),
    };
    let cfg = if path.exists() {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取配置文件失败: {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("解析配置文件失败: {}", path.display()))?
    } else {
        tracing::warn!(
            "未找到配置文件 {}，使用默认配置（token 必须靠环境变量或 bot_token_file 提供）",
            path.display()
        );
        Config::default()
    };
    cfg.validate()?;
    Ok(cfg)
}

/// 生成一份示例配置（不含 token）
pub fn example_config() -> String {
    format!(
        r#"# bolloon bot gateway 配置示例
# token 请放在环境变量 {env} 或 0600 文件里，不要写在这里。

[telegram]
bot_token_env = "{env}"
# bot_token_file = "~/.bolloon/telegram.token"
api_base_url = "https://api.telegram.org"
poll_timeout_secs = 30
# 允许的 chat / user id，非空即白名单
# allowed_chat_ids = [123456789]
# allowed_user_ids = [123456789]
# 纯 DIAP 时可设 enabled = false（默认 true；run 需要 Telegram token）

# QQ 机器人（WebSocket 网关 + REST 发送）。token 可直接是 app access token，
# 也可留空用 app_id/client_secret 自动获取（有效期 ~2h，代码会缓存）。
# [qq]
# enabled = true
# token_env = "QQ_BOT_TOKEN"
# app_id = "1234567890"
# client_secret = "xxx"
# allowed_chat_ids = ["GROUP_OPENID"]   # 群 openid（留空=允许）
# allowed_user_ids = ["USER_OPENID"]    # 用户 openid（留空=允许）

# 微信（iLink 长轮训）。token 为登录后取得；sync_buf 保存在 state.json。
# [weixin]
# enabled = true
# token_env = "WEIXIN_TOKEN"
# account_id = ""                       # 机器人自身 user id（用于判断群/私聊，可空）
# allowed_chat_ids = ["room_or_user_id"]
# allowed_user_ids = ["from_user_id"]

# DIAP 原生直连（iroh；需要 --features diap-backend 构建）
# enabled = true
# allow_all = false
# allowed_node_ids = ["<peer node id>"]                      # 私聊/发送者白名单
# allowed_chat_ids = ["<group/coordinator node id>"]          # 群/协调者
# once_timeout_secs = 30

[local]
api_url = "http://127.0.0.1:54188"
request_timeout_secs = 120

[gateway]
state_file = "~/.bolloon/gateway/state.json"
max_reply_chars = 3800
typing_interval_secs = 4
"#,
        env = default_token_env()
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_from_env_beats_config() {
        let key = "BOLLOON_GW_TEST_TOKEN";
        // SAFETY: 测试独占进程内该变量名，且仅本断言使用
        unsafe { std::env::set_var(key, "env-token") };
        let cfg = Config {
            telegram: TelegramConfig {
                bot_token_env: key.to_string(),
                bot_token: Some("file-token".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(cfg.resolve_token().unwrap(), "env-token");
        unsafe { std::env::remove_var(key) };

        let cfg2 = Config {
            telegram: TelegramConfig {
                bot_token_env: key.to_string(),
                bot_token: Some("file-token".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(cfg2.resolve_token().unwrap(), "file-token");
    }

    #[test]
    fn missing_token_is_error() {
        let cfg = Config::default();
        let cfg = Config {
            telegram: TelegramConfig {
                bot_token_env: "BOLLOON_GW_TEST_TOKEN_MISSING".to_string(),
                ..Default::default()
            },
            ..cfg
        };
        assert!(cfg.resolve_token().is_err());
    }
}
