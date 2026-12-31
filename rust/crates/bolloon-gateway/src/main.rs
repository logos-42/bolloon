//! bolloon-gateway 入口
//!
//! 用法:
//!   bolloon-gateway run [--config PATH]
//!   bolloon-gateway once [--config PATH]
//!   bolloon-gateway status [--config PATH]
//!   bolloon-gateway init-config [--config PATH] [--force]
//!   bolloon-gateway version

use std::path::PathBuf;

use anyhow::{Context, Result};

fn print_help() {
    println!(
        "bolloon-gateway {} — Telegram 网关（把 bot 消息接进本地 bolloon agent）

用法:
  bolloon-gateway run [--config PATH]        长轮询常驻（默认 ~/.bolloon/gateway.toml）
  bolloon-gateway once [--config PATH]       取一批消息后退出
  bolloon-gateway status [--config PATH]     打印配置/账本/本地 API 健康
  bolloon-gateway init-config [--config PATH] [--force]   写示例配置
  bolloon-gateway version

环境变量:
  BOLLOON_TELEGRAM_TOKEN        bot token（优先于配置文件明文）
  BOLLOON_GATEWAY_LOG           tracing 过滤器（默认 info）",
        env!("CARGO_PKG_VERSION")
    );
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path: Option<PathBuf> = None;
    let mut command = "run";
    let mut force_init = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" | "-c" => {
                i += 1;
                let value = args.get(i).context("--config 需要参数")?;
                config_path = Some(PathBuf::from(value));
            }
            "--force" => force_init = true,
            "run" => command = "run",
            "once" => command = "once",
            "status" => command = "status",
            "init-config" => command = "init-config",
            "version" | "--version" | "-V" => {
                println!("bolloon-gateway {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "help" | "--help" | "-h" => {
                print_help();
                return Ok(());
            }
            other => anyhow::bail!("未知参数: {other}\n\n运行 `bolloon-gateway help` 看用法"),
        }
        i += 1;
    }

    let filter = std::env::var("BOLLOON_GATEWAY_LOG").unwrap_or_else(|_| "info".to_string());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();

    match command {
        "run" => bolloon_gateway::run_loop(config_path.as_deref(), false).await,
        "once" => bolloon_gateway::run_loop(config_path.as_deref(), true).await,
        "status" => bolloon_gateway::status(config_path.as_deref()).await,
        "init-config" => bolloon_gateway::init_config(config_path.as_deref(), force_init),
        _ => unreachable!(),
    }
}
