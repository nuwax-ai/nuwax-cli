#[macro_use]
extern crate rust_i18n;
i18n!("../locales", fallback = ["en", "zh-CN"]);

use clap::Parser;
use client_core::container::{detect_compose_command_type, set_compose_command_type};
use client_core::{DuckError, environment::Environment};
use nuwax_cli::{
    AutoUpgradeDeployCommand, Cli, CliApp, Commands, UpgradeSubcommand,
    check_and_install_nuwax_cli_update_early, format_error, format_error_with_env, run_diff_sql,
    run_init, setup_logging_with_deploy_log,
};
use rust_i18n::set_locale;
use std::borrow::Cow;
use tracing::{error, info, warn};

/// 从原始命令行参数里找出 `--lang` 的取值（`--lang zh-CN` 与 `--lang=zh-CN` 都认）。
fn requested_lang(args: &[String]) -> Option<String> {
    for (i, arg) in args.iter().enumerate() {
        let raw = if arg == "--lang" {
            args.get(i + 1).map(String::as_str)
        } else {
            arg.strip_prefix("--lang=")
        };
        if let Some(raw) = raw {
            let raw = raw.trim();
            if !raw.is_empty() {
                return Some(raw.to_string());
            }
        }
    }
    None
}

/// 把用户给的语言名对应到有文案的语言；大小写与 `-` / `_` 的写法差异都接受。
/// 返回 `None` 表示没有对应文案。
fn resolve_locale<'a>(requested: &str, available: &'a [Cow<'static, str>]) -> Option<&'a str> {
    let normalize = |s: &str| s.to_ascii_lowercase().replace(['-', '_'], "");
    available
        .iter()
        .find(|l| l.as_ref() == requested)
        .or_else(|| {
            available
                .iter()
                .find(|l| normalize(l) == normalize(requested))
        })
        .map(Cow::as_ref)
}

/// 设置语言并返回不支持的 `--lang` 取值（供调用方在日志初始化后提示）。
///
/// 默认英文；`--lang en / zh-CN / zh-TW` 切换运行提示的语言。在解析参数之前从原始参数里预读，
/// 这样 clap 的报错与运行提示保持同一种语言。
fn detect_and_set_language() -> Option<String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let requested = match requested_lang(&args) {
        Some(lang) => lang,
        None => {
            set_locale("en");
            return None;
        }
    };
    let available = available_locales!();
    match resolve_locale(&requested, &available) {
        Some(locale) => {
            set_locale(locale);
            None
        }
        None => {
            set_locale("en");
            Some(requested)
        }
    }
}

/// 自动部署升级类命令的动作名（用于归档日志文件名）；其他命令不自动归档日志。
fn deployment_action_name(command: &Commands) -> Option<&'static str> {
    match command {
        Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::Run { .. }) => Some("run"),
        Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::RegistryDeploy { .. }) => {
            Some("registry-deploy")
        }
        Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::OfflineDeploy { .. }) => {
            Some("offline-deploy")
        }
        Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::SyncMysql { .. }) => {
            Some("sync-mysql")
        }
        _ => None,
    }
}

const DEPLOY_LOG_DIR_DEFAULT: &str = "deploy_logs";
const DEPLOY_LOG_DIR_ENV: &str = "NUWAX_DEPLOY_LOG_DIR";
const DEPLOY_LOG_FILE_PREFIX: &str = "auto-upgrade-deploy";

/// 解析并创建本次部署日志的归档路径：默认在工作目录的 `deploy_logs/` 下
/// （与 `temp_sql/`、`history_sql/` 平级），可用 `NUWAX_DEPLOY_LOG_DIR` 覆盖目录。
/// 若设置了 `DUCK_LOG_FILE` 则保持旧的文件日志行为，不重复指定。
fn deployment_log_path(command: &Commands) -> Option<std::path::PathBuf> {
    let action = deployment_action_name(command)?;
    if std::env::var_os("DUCK_LOG_FILE").is_some() {
        return None;
    }
    let configured = std::env::var_os(DEPLOY_LOG_DIR_ENV).map_or_else(
        || std::path::PathBuf::from(DEPLOY_LOG_DIR_DEFAULT),
        std::path::PathBuf::from,
    );
    let directory = if configured.is_absolute() {
        configured
    } else {
        std::env::current_dir().ok()?.join(configured)
    };
    if let Err(error) = std::fs::create_dir_all(&directory) {
        eprintln!(
            "Warning: failed to create deployment log directory {}: {error}",
            directory.display()
        );
        return None;
    }
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    Some(directory.join(format!("{DEPLOY_LOG_FILE_PREFIX}-{action}_{timestamp}.log")))
}

#[tokio::main]
async fn main() {
    // Initialize rustls with ring crypto provider (replaces system OpenSSL dependency)
    // This must be done before any TLS/HTTPS connections are made
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("Failed to install rustls ring crypto provider");

    // 语言：默认英文，--lang 可切换；在解析参数之前设置，clap 的报错与运行提示才会一致。
    let unsupported_lang = detect_and_set_language();

    // 解析命令行参数
    let cli = Cli::parse();

    // 设置日志记录（日志走 stderr，stdout 留给数据输出）
    // 必须先于环境提示：否则下面提示里的 warn! 会因 tracing 订阅者尚未安装而被丢弃
    let deploy_log_path = deployment_log_path(&cli.command);
    let active_deploy_log = setup_logging_with_deploy_log(cli.verbose, deploy_log_path);
    if deployment_action_name(&cli.command).is_some()
        && let Some(path) = active_deploy_log.as_ref()
    {
        info!(
            log_file = %path.display(),
            "📝 Deployment log is being archived to file"
        );
    }

    if let Some(lang) = unsupported_lang {
        let supported = available_locales!().join(" / ");
        warn!("Unsupported --lang \"{lang}\"; using English. Supported: {supported}");
    }

    // 检测环境并显示提示
    let environment = Environment::from_env();
    if environment.is_testing() {
        warn!("⚠️  RUNNING IN TESTING MODE");
        warn!("   Environment: {env}", env = environment.display_name());
        warn!(
            "   Version manifest (beta): {url}",
            url = client_core::constants::api::endpoints::DOCKER_VERSION_OSS_BETA
        );
        warn!("   Configuration: config-test.toml (if exists)");
        warn!("   Use Ctrl+C to cancel if this is not intended");
        warn!("   Waiting 2 seconds...");

        // 给用户时间看到警告
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        warn!("🚀 Starting in Testing Environment...");
    }

    // `init` 命令是特例，它不需要预先加载配置
    if let Commands::Init { force } = cli.command {
        if let Err(e) = run_init(force).await {
            error!(
                "❌ Initialization failed: {error}",
                error = format_error(&e)
            );
            std::process::exit(1);
        }
        return;
    }

    // `status` 命令特殊处理：即使应用初始化失败也要显示基本信息
    if let Commands::Status = cli.command {
        // 总是先显示客户端版本信息（内置的，不依赖配置）
        nuwax_cli::show_client_version();

        // 尝试初始化应用显示完整状态
        match CliApp::new_with_auto_config().await {
            Ok(app) => {
                // 应用初始化成功，显示完整状态信息
                if let Err(e) = nuwax_cli::run_status_details(&app).await {
                    error!(
                        "❌ Failed to get detailed status: {error}",
                        error = format_error_with_env(&e, app.docker_manager.get_env_file())
                    );
                }
            }
            Err(e) => {
                // 应用初始化失败，显示友好提示
                error!(
                    "⚠️  Unable to get full status info: {error}",
                    error = format_error(&e)
                );
                info!("");
                info!("💡 Possible reasons:");
                info!("   - Current directory is not Nuwax Cli ent working directory");
                info!("   - Configuration or database file not in current directory");
                info!("   - Database file locked by another process");
                info!("");
                info!("🔧 Solutions:");
                info!("   1. Switch to Nuwax Cli ent initialized directory (contains config.toml)");
                info!("   2. Or run 'nuwax-cli init' in a new directory to reinitialize");
                info!("   3. Ensure no other nuwax-cli process is running");
            }
        }
        return;
    }

    // `diff-sql` 命令特殊处理：不需要数据库初始化，纯文件操作
    if let Commands::DiffSql {
        old_sql,
        new_sql,
        old_version,
        new_version,
        output,
    } = cli.command
    {
        if let Err(e) = run_diff_sql(old_sql, new_sql, old_version, new_version, output).await {
            error!(
                "❌ SQL diff comparison failed: {error}",
                error = format_error(&e)
            );
            std::process::exit(1);
        }
        return;
    }

    // `device-info` 命令特殊处理：本机采集，不依赖配置/数据库初始化
    if let Commands::DeviceInfo {
        json,
        apply,
        refresh,
    } = cli.command
    {
        if let Err(e) = nuwax_cli::run_device_info(json, apply, refresh).await {
            error!("❌ Device info failed: {error}", error = format_error(&e));
            std::process::exit(1);
        }
        return;
    }

    // `pkg-registry` 命令特殊处理：离线包私服的安装/启停/校验，不依赖 CliApp / 业务数据库
    if let Commands::PkgRegistry(pkg_cmd) = cli.command {
        if let Err(e) = nuwax_cli::run_pkg_registry(pkg_cmd).await {
            error!("❌ pkg-registry failed: {error}", error = format_error(&e));
            std::process::exit(1);
        }
        return;
    }

    // 🚀 特殊处理：AutoUpgradeDeploy 命令需要优先检查CLI版本更新（在任何数据库初始化之前）
    // 但 offline-deploy 是离线命令，跳过 CLI 版本检查
    if let Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::OfflineDeploy { .. }) =
        &cli.command
    {
        info!("🔍 Offline-deploy command detected, skipping CLI version check (offline mode)...");
    } else if let Commands::AutoUpgradeDeploy(_) = &cli.command {
        info!("🔍 AutoUpgradeDeploy command detected, prioritizing CLI version check...");
        if let Err(e) = check_and_install_nuwax_cli_update_early().await {
            error!(
                "❌ CLI version check failed: {error}",
                error = format_error(&e)
            );
            std::process::exit(1);
        }
        // 如果有更新，上面的函数会直接退出进程，不会继续执行到这里
        info!("✅ CLI version check complete, continuing with AutoUpgradeDeploy command");

        // 🔍 检测 Docker Compose 命令类型（仅在此处检测一次，后续直接使用）
        let compose_type = detect_compose_command_type().await;
        set_compose_command_type(compose_type);
    }

    // 🚀 特殊处理：upgrade download 命令不需要数据库初始化
    if let Commands::Upgrade {
        subcommand: Some(UpgradeSubcommand::Download { .. }),
        ..
    } = &cli.command
    {
        match nuwax_cli::run_download(Some(&cli.config)).await {
            Ok(_) => return,
            Err(e) => {
                error!("❌ Download failed: {error}", error = format_error(&e));
                std::process::exit(1);
            }
        }
    }

    // 对于其他所有命令，我们需要加载配置并初始化App
    let mut app = match CliApp::new_with_config_path(&cli.config).await {
        Ok(app) => app,
        Err(e) => {
            // 检查错误的根本原因是否是ConfigNotFound
            let mut source = e.source();
            let mut is_config_not_found = false;
            while let Some(err) = source {
                if err.downcast_ref::<DuckError>().is_some()
                    && let Some(DuckError::ConfigNotFound) = err.downcast_ref::<DuckError>()
                {
                    is_config_not_found = true;
                    break;
                }
                source = err.source();
            }

            if is_config_not_found {
                error!(
                    "❌ Configuration file '{file}' not found.",
                    file = cli.config.display()
                );
                error!("👉 Please run 'nuwax-cli init' first to create configuration file.");
            } else {
                error!(
                    "❌ Application initialization failed: {error}",
                    error = format_error(&e)
                );
            }
            std::process::exit(1);
        }
    };

    // 运行命令
    if let Err(e) = app.run_command(cli.command).await {
        error!(
            "❌ Operation failed: {error}",
            error = format_error_with_env(&e, app.docker_manager.get_env_file())
        );
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lang_flag_forms() {
        assert_eq!(
            requested_lang(&args(&["status", "--lang", "zh-CN"])).as_deref(),
            Some("zh-CN")
        );
        assert_eq!(
            requested_lang(&args(&["--lang=zh-TW", "status"])).as_deref(),
            Some("zh-TW")
        );
        assert_eq!(requested_lang(&args(&["status"])), None);
        // 空取值不算：继续往后找
        assert_eq!(
            requested_lang(&args(&["--lang=", "--lang", "en"])).as_deref(),
            Some("en")
        );
    }

    fn available() -> Vec<Cow<'static, str>> {
        ["en", "zh-CN", "zh-TW"]
            .iter()
            .map(|s| Cow::Borrowed(*s))
            .collect()
    }

    #[test]
    fn locale_resolution_accepts_case_and_separator_variants() {
        let available = available();
        assert_eq!(resolve_locale("en", &available), Some("en"));
        assert_eq!(resolve_locale("zh-cn", &available), Some("zh-CN"));
        assert_eq!(resolve_locale("zh_TW", &available), Some("zh-TW"));
        assert_eq!(resolve_locale("fr", &available), None);
    }

    #[test]
    fn deployment_log_actions_cover_deploy_and_sync_commands() {
        for (args, expected) in [
            (vec!["nuwax-cli", "auto-upgrade-deploy", "run"], "run"),
            (
                vec!["nuwax-cli", "auto-upgrade-deploy", "registry-deploy"],
                "registry-deploy",
            ),
            (
                vec!["nuwax-cli", "auto-upgrade-deploy", "sync-mysql"],
                "sync-mysql",
            ),
        ] {
            let cli = Cli::parse_from(args);
            assert_eq!(deployment_action_name(&cli.command), Some(expected));
        }
        let status = Cli::parse_from(["nuwax-cli", "status"]);
        assert_eq!(deployment_action_name(&status.command), None);
    }
}
