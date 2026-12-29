use crate::project_info::{metadata, version_info};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Upgrade related parameters
#[derive(Args, Debug)]
pub struct UpgradeArgs {
    /// Force re-download (for corrupted files), will download complete service package
    #[arg(long)]
    pub force: bool,

    /// Only check for available upgrade versions, do not download
    #[arg(long)]
    pub check: bool,
}

/// Upgrade subcommands
#[derive(Subcommand, Debug)]
pub enum UpgradeSubcommand {
    /// Download latest Docker service package to local cache
    Download {
        /// Compatibility flag; download always produces a full package.
        #[arg(long, hide = true)]
        full: bool,
    },
    /// Check available upgrades (existing behavior)
    Check {
        /// Force re-download (for corrupted files)
        #[arg(long)]
        force: bool,
    },
}

/// Auto backup related commands
#[derive(Subcommand, Debug)]
pub enum AutoBackupCommand {
    /// Execute a manual backup immediately
    Run,
    /// Show backup status and history
    Status,
}

/// Auto upgrade deploy related commands
#[derive(Subcommand, Debug)]
pub enum AutoUpgradeDeployCommand {
    /// Execute auto upgrade deploy immediately
    Run {
        /// Specify frontend service port (default: port 80)
        #[arg(
            long,
            help = "Specify frontend service port, corresponds to FRONTEND_HOST_PORT variable in docker-compose.yml (default: port 80)"
        )]
        port: Option<u16>,
        /// Specify custom docker-compose config file path
        #[arg(
            long,
            help = "Specify custom docker-compose config file path (default: docker/docker-compose.yml)"
        )]
        config: Option<PathBuf>,
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
        /// Force a full re-download even when the local version already matches the
        /// channel pointer (cross-channel switch on the same version, corrupted caches)
        #[arg(
            long,
            help = "Force full upgrade even if the target version is already deployed"
        )]
        force_full: bool,
    },
    /// Deploy from the registry channel: the slim package carries no offline image tars,
    /// every image in the package Compose is pulled before services stop, and the ones the
    /// delivery manifest registered are identity-checked
    RegistryDeploy {
        /// Specify frontend service port (default: port 80)
        #[arg(
            long,
            help = "Specify frontend service port, corresponds to FRONTEND_HOST_PORT variable in docker-compose.yml (default: port 80)"
        )]
        port: Option<u16>,
        /// Specify custom docker-compose config file path
        #[arg(
            long,
            help = "Specify custom docker-compose config file path (default: docker/docker-compose.yml)"
        )]
        config: Option<PathBuf>,
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
        /// Force a full re-download even when the local version already matches the
        /// channel pointer (cross-channel switch on the same version, corrupted caches)
        #[arg(
            long,
            help = "Force full upgrade even if the target version is already deployed"
        )]
        force_full: bool,
    },
    /// Show current auto upgrade configuration
    Status,
    /// Synchronize MySQL schema from the currently installed deployment package without redeploying
    SyncMysql {
        /// Manually specify target schema SQL file (repeatable). Each file must contain
        /// exactly one `USE <database>;` statement; when omitted, use the installed
        /// package templates under docker/config.
        #[arg(long = "sql-file", value_name = "PATH")]
        sql_files: Vec<PathBuf>,
        /// Specify custom docker-compose config file path
        #[arg(
            long,
            help = "Specify custom docker-compose config file path (default: docker/docker-compose.yml)"
        )]
        config: Option<PathBuf>,
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
    },
    /// Offline deployment from local archive (全量升级模式)
    OfflineDeploy {
        /// Local archive file path
        #[arg(long, help = "Path to local archive file")]
        archive: PathBuf,
        /// Target version for deployment
        #[arg(long, help = "Target version for deployment")]
        version: String,
        /// Specify frontend service port
        #[arg(long)]
        port: Option<u16>,
        /// Specify custom docker-compose config file path
        #[arg(long)]
        config: Option<PathBuf>,
        /// Specify docker-compose project name
        #[arg(short = 'p', long)]
        project: Option<String>,
    },
}

/// Client update related commands
#[derive(Subcommand, Debug)]
pub enum CheckUpdateCommand {
    /// Check latest version information
    Check,
    /// Install specified version or latest version
    Install {
        /// Specify version number (install latest if not specified)
        #[arg(long)]
        version: Option<String>,
        /// Force reinstall even if already latest version
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum DockerServiceCommand {
    /// Start Docker services
    Start {
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
    },
    /// Stop Docker services
    Stop {
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
    },
    /// Restart Docker services
    Restart {
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
    },
    /// Check service status
    Status {
        /// Specify docker-compose project name
        #[arg(
            short = 'p',
            long,
            help = "Specify docker-compose project name (default: read from compose file or use 'docker')"
        )]
        project: Option<String>,
    },
    /// Restart specified container
    RestartContainer {
        /// Container name
        container_name: String,
    },
    /// Load Docker images
    LoadImages,
    /// Setup image tags
    SetupTags,
    /// Show architecture information
    ArchInfo,
    /// List Docker images (using ducker)
    ListImages,
    /// Check and create mount directories in docker-compose.yml
    CheckMountDirs,
}

/// Cache management related commands
#[derive(Subcommand, Debug)]
pub enum CacheCommand {
    /// Clear all cache files
    Clear,
    /// Show cache usage
    Status,
    /// Clean download cache (keep latest versions)
    CleanDownloads {
        /// Number of versions to keep
        #[arg(long, default_value = "3", help = "Number of versions to keep")]
        keep: u32,
    },
}

/// Package registry (npm / PyPI) offline deployment commands
///
/// Naming note: avoids `registry` (already used for the Docker image registry
/// / slim channel, see `AutoUpgradeDeployCommand::RegistryDeploy`).
#[derive(Subcommand, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum PkgRegistryCommand {
    /// Install registry software package (images + compose source); optionally import a data package
    Install {
        /// Path to the registry software package (.tar.gz, kind=registry)
        #[arg(long)]
        package: PathBuf,
        /// Optional path to an offline data package (.tar.gz, kind=data)
        #[arg(long)]
        data: Option<PathBuf>,
        /// Registry mode: offline (default, zero egress) or online (upstream fallback)
        #[arg(long, value_parser = ["offline", "online"])]
        mode: Option<String>,
        /// npm (Verdaccio) host port
        #[arg(long)]
        verdaccio_port: Option<u16>,
        /// PyPI (devpi) host port
        #[arg(long)]
        devpi_port: Option<u16>,
        /// Custom devpi root password (default: random generated)
        #[arg(long)]
        password: Option<String>,
        /// Allow installing over an existing installation (data preserved)
        #[arg(long)]
        force: bool,
        /// Allow bundle architecture to differ from host architecture (debug only)
        #[arg(long)]
        allow_arch_mismatch: bool,
        /// Optional HTTPS ingress: none (default) or pingap
        #[arg(long, value_parser = ["none", "pingap"])]
        ingress: Option<String>,
        /// Public npm hostname when ingress=pingap (e.g. npm.pkg.example.internal)
        #[arg(long)]
        npm_host: Option<String>,
        /// Public PyPI hostname when ingress=pingap (e.g. pypi.pkg.example.internal)
        #[arg(long)]
        pypi_host: Option<String>,
        /// TLS certificate file (PEM chain) for ingress=pingap
        #[arg(long)]
        tls_cert: Option<PathBuf>,
        /// TLS private key file (PEM) for ingress=pingap
        #[arg(long)]
        tls_key: Option<PathBuf>,
        /// TLS certificate mode when ingress=pingap: manual | auto (self-signed CA auto generation) | acme-http (Let's Encrypt HTTP-01) | acme-dns (Let's Encrypt DNS-01)
        #[arg(long, value_parser = ["manual", "auto", "acme-http", "acme-dns"])]
        tls_mode: Option<String>,
        /// ACME DNS-01 provider: ali | cf | huawei | tencent | webhook (required for --tls-mode acme-dns)
        #[arg(long)]
        acme_dns_provider: Option<String>,
        /// ACME DNS-01 service URL containing provider credentials (required for --tls-mode acme-dns)
        #[arg(long)]
        acme_dns_service_url: Option<String>,
        /// Certificate domains (comma separated) for ingress=pingap; default "<npm-host>,<pypi-host>".
        /// Supports a leading wildcard (e.g. "*.pkg.example.com,pkg.example.com") for acme-dns/auto certs.
        #[arg(long)]
        cert_domains: Option<String>,
        /// Host HTTP port mapped to Pingap 80 (default 80; 0 not supported here, use env)
        #[arg(long)]
        http_port: Option<u16>,
        /// Host HTTPS port mapped to Pingap 443 (default 443)
        #[arg(long)]
        https_port: Option<u16>,
    },
    /// Update registry software package (reload images + rewrite compose source; data preserved)
    Update {
        /// Path to the registry software package (.tar.gz, kind=registry)
        #[arg(long)]
        package: PathBuf,
        /// Allow bundle architecture to differ from host architecture (debug only)
        #[arg(long)]
        allow_arch_mismatch: bool,
    },
    /// Update cached offline data only (from a data package, kind=data)
    UpdateData {
        /// Path to the offline data package (.tar.gz, kind=data)
        #[arg(long)]
        bundle: PathBuf,
        /// Number of old data backups to keep (default 3; 0 = keep all)
        #[arg(long, default_value_t = 3)]
        keep_backups: usize,
        /// Allow bundle architecture to differ from host architecture (debug only)
        #[arg(long)]
        allow_arch_mismatch: bool,
    },
    /// Export cached offline data as a data package (kind=data) for distribution
    Export {
        /// Output directory (default: current directory)
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Data revision label (default: current date YYYYMMDD)
        #[arg(long)]
        data_rev: Option<String>,
        /// Architecture label (default: from installed manifest, else current arch)
        #[arg(long)]
        arch: Option<String>,
    },
    /// Show package registry service status
    Status,
    /// Start package registry services
    Start,
    /// Stop package registry services (data kept)
    Stop,
    /// Restart package registry services
    Restart,
    /// Verify an installed registry or a bundle file
    Verify {
        /// Verify the given bundle instead of the installed registry
        #[arg(long)]
        bundle: Option<PathBuf>,
    },
    /// Stop and remove registry containers (optionally delete data)
    Uninstall {
        /// Also delete the data directory (cached packages are lost)
        #[arg(long)]
        purge_data: bool,
    },
    /// Diagnose registry environment and configuration
    Doctor,
    /// Integrate the registry into a Docker Compose platform (patch platform .env / rcoder config)
    Env {
        /// Apply integration to platform files
        #[arg(long)]
        apply: bool,
        /// Remove integration from platform files
        #[arg(long)]
        remove: bool,
        /// Show integration status (default when no action is given)
        #[arg(long)]
        status: bool,
        /// Platform docker directory (default ./docker)
        #[arg(long, default_value = "./docker")]
        platform_dir: PathBuf,
        /// Host/IP used by platform containers to reach the registry (default auto-detect / existing)
        #[arg(long)]
        host: Option<String>,
        /// Full npm registry URL (e.g. https://npm.pkg.example.internal); takes precedence over --host
        #[arg(long)]
        npm_url: Option<String>,
        /// Full PyPI simple index URL (e.g. https://pypi.pkg.example.internal/root/pypi/+simple/)
        #[arg(long)]
        pypi_url: Option<String>,
        /// CA bundle path inside platform/sandbox containers (e.g. /etc/ssl/certs/nuwax-corp-ca.pem)
        #[arg(long)]
        ca_cert_path: Option<String>,
        /// Compose file(s) to patch (relative to --platform-dir or absolute); repeatable.
        /// Default: auto-detect docker-compose.yml / docker-compose-test.yml / docker-compose-image-test.yml
        #[arg(long = "compose-file")]
        compose_files: Vec<PathBuf>,
        /// rcoder config.yml path (relative to --platform-dir or absolute).
        /// Default: auto-detect config/rcoder/config.yml or rcoder/config.yml
        #[arg(long)]
        rcoder_config: Option<PathBuf>,
    },
}

/// Nuwax CLI - Docker service management and upgrade tool
#[derive(Parser)]
#[command(name = "nuwax-cli")]
#[command(about = metadata::PROJECT_DESCRIPTION)]
#[command(version = version_info::CLI_VERSION)]
#[command(long_about = metadata::display::DESCRIPTION_LONG)]
#[command(author = metadata::PROJECT_AUTHORS)]
pub struct Cli {
    /// Configuration file path
    #[arg(short, long, default_value = "config.toml")]
    pub config: PathBuf,

    /// Verbose output
    #[arg(short, long)]
    pub verbose: bool,

    /// Language setting (zh-CN, zh-TW, en)
    #[arg(long, global = true)]
    pub lang: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub enum Commands {
    /// Show service status and version information
    Status,
    /// Initialize client on first use, create configuration file and database
    Init {
        /// Force overwrite if configuration file already exists
        #[arg(long)]
        force: bool,
    },
    /// Check client updates
    #[command(subcommand)]
    CheckUpdate(CheckUpdateCommand),
    /// Show current API configuration
    ApiInfo,
    /// Download Docker service files
    Upgrade {
        #[command(subcommand)]
        subcommand: Option<UpgradeSubcommand>,

        #[command(flatten)]
        args: UpgradeArgs,
    },
    /// List all backups
    ListBackups,
    /// Restore from backup
    Rollback {
        /// Backup ID (optional, will show interactive selection if not provided)
        backup_id: Option<i64>,
        /// Force overwrite
        #[arg(long)]
        force: bool,
        /// Output JSON format backup list (for GUI integration)
        #[arg(long)]
        list_json: bool,
        /// Whether to rollback data files, default no
        #[arg(
            long,
            default_value = "false",
            help = "Whether to rollback data files, default no"
        )]
        rollback_data: bool,
    },
    /// Docker service related commands
    #[command(subcommand)]
    DockerService(DockerServiceCommand),

    /// 🐋 A terminal application for managing Docker containers
    Ducker {
        /// Arguments passed to ducker
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Auto backup management
    #[command(subcommand)]
    AutoBackup(AutoBackupCommand),

    /// Auto upgrade deploy
    #[command(subcommand)]
    AutoUpgradeDeploy(AutoUpgradeDeployCommand),

    /// Cache management
    #[command(subcommand)]
    Cache(CacheCommand),

    /// Compare two SQL files and generate diff SQL
    DiffSql {
        /// Old version SQL file path
        #[arg(help = "Old version SQL file path")]
        old_sql: PathBuf,
        /// New version SQL file path
        #[arg(help = "New version SQL file path")]
        new_sql: PathBuf,
        /// Old version number (optional)
        #[arg(long, help = "Old version number for diff description")]
        old_version: Option<String>,
        /// New version number (optional)
        #[arg(long, help = "New version number for diff description")]
        new_version: Option<String>,
        /// Output file name (optional, default: upgrade_diff.sql)
        #[arg(
            long,
            default_value = "upgrade_diff.sql",
            help = "Diff SQL output file name"
        )]
        output: String,
    },

    /// Show host device fingerprint (machine identity for license binding)
    DeviceInfo {
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
        /// Collect and write device fingerprint into docker/.env
        #[arg(long)]
        apply: bool,
        /// Ignore frozen fingerprint and rebind to current hardware
        #[arg(long)]
        refresh: bool,
    },

    /// Offline package registry (npm / PyPI) deployment
    #[command(subcommand)]
    PkgRegistry(PkgRegistryCommand),
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_legacy_upgrade_command() {
        let cli = Cli::parse_from(["nuwax-cli", "upgrade"]);

        match cli.command {
            Commands::Upgrade { subcommand, args } => {
                assert!(subcommand.is_none());
                assert!(!args.check);
                assert!(!args.force);
            }
            _ => panic!("expected upgrade command"),
        }
    }

    #[test]
    fn parses_legacy_upgrade_check_and_force_flags() {
        let cli = Cli::parse_from(["nuwax-cli", "upgrade", "--check", "--force"]);

        match cli.command {
            Commands::Upgrade { subcommand, args } => {
                assert!(subcommand.is_none());
                assert!(args.check);
                assert!(args.force);
            }
            _ => panic!("expected upgrade command"),
        }
    }

    #[test]
    fn parses_upgrade_check_subcommand() {
        let cli = Cli::parse_from(["nuwax-cli", "upgrade", "check", "--force"]);

        match cli.command {
            Commands::Upgrade {
                subcommand: Some(UpgradeSubcommand::Check { force }),
                args,
            } => {
                assert!(force);
                assert!(!args.check);
                assert!(!args.force);
            }
            _ => panic!("expected upgrade check command"),
        }
    }

    #[test]
    fn parses_upgrade_download_subcommand() {
        let cli = Cli::parse_from(["nuwax-cli", "upgrade", "download", "--full"]);

        match cli.command {
            Commands::Upgrade {
                subcommand: Some(UpgradeSubcommand::Download { full }),
                args,
            } => {
                assert!(full);
                assert!(!args.check);
                assert!(!args.force);
            }
            _ => panic!("expected upgrade download command"),
        }
    }

    #[test]
    fn parses_registry_deploy_subcommand() {
        let cli = Cli::parse_from([
            "nuwax-cli",
            "auto-upgrade-deploy",
            "registry-deploy",
            "--port",
            "8081",
            "--project",
            "agent",
        ]);

        match cli.command {
            Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::RegistryDeploy {
                port,
                config,
                project,
                force_full,
            }) => {
                assert_eq!(port, Some(8081));
                assert_eq!(config, None);
                assert_eq!(project.as_deref(), Some("agent"));
                // 默认 false：同版本仍判 NoUpgrade，跨通道换包必须显式要求。
                assert!(!force_full);
            }
            _ => panic!("expected registry deploy command"),
        }
    }

    #[test]
    fn force_full_flag_wires_through_both_deploy_commands() {
        // --force-full 是同版本跨通道换包/强制重下的唯一入口，两条部署命令都要能接。
        for args in [
            vec!["nuwax-cli", "auto-upgrade-deploy", "run", "--force-full"],
            vec![
                "nuwax-cli",
                "auto-upgrade-deploy",
                "registry-deploy",
                "--force-full",
            ],
        ] {
            let cli = Cli::parse_from(&args);
            let force_full = match cli.command {
                Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::Run {
                    force_full, ..
                }) => force_full,
                Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::RegistryDeploy {
                    force_full,
                    ..
                }) => force_full,
                _ => panic!("expected a deploy command: {args:?}"),
            };
            assert!(force_full, "{args:?}");
        }
    }

    #[test]
    fn registry_deploy_is_a_sibling_of_run_not_a_flag_on_it() {
        // 通道选择必须是显式命令：`run` 永远读离线清单，瘦部署永远读 registry 清单，
        // 一个被敲错的 flag 不该让部署拿到另一种包。
        let cli = Cli::parse_from(["nuwax-cli", "auto-upgrade-deploy", "run"]);
        assert!(matches!(
            cli.command,
            Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::Run { .. })
        ));
        assert!(
            Cli::try_parse_from(["nuwax-cli", "auto-upgrade-deploy", "run", "--registry"]).is_err()
        );
    }

    #[test]
    fn parses_sync_mysql_subcommand() {
        let cli = Cli::parse_from([
            "nuwax-cli",
            "auto-upgrade-deploy",
            "sync-mysql",
            "--sql-file",
            "docker/config/init_mysql.sql",
            "--sql-file",
            "docker/config/init_mysql_im.sql",
            "--config",
            "docker/custom-compose.yml",
            "-p",
            "nuwax146",
        ]);
        match cli.command {
            Commands::AutoUpgradeDeploy(AutoUpgradeDeployCommand::SyncMysql {
                sql_files,
                config,
                project,
            }) => {
                assert_eq!(
                    sql_files,
                    vec![
                        std::path::PathBuf::from("docker/config/init_mysql.sql"),
                        std::path::PathBuf::from("docker/config/init_mysql_im.sql"),
                    ]
                );
                assert_eq!(
                    config.as_deref(),
                    Some(std::path::Path::new("docker/custom-compose.yml"))
                );
                assert_eq!(project.as_deref(), Some("nuwax146"));
            }
            _ => panic!("expected sync-mysql command"),
        }
    }
}
