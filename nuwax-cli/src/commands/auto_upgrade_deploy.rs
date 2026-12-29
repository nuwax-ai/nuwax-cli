use crate::app::CliApp;
use crate::cli::AutoUpgradeDeployCommand;
use crate::commands::{backup, docker_service, update};
use crate::docker_service::health_check::HealthChecker;
use anyhow::{Context, Result};
use client_core::constants::sql;
use client_core::container::DockerManager;
use client_core::mysql_executor::{MySqlConfig, MySqlExecutor};
use client_core::sql_diff::generate_live_schema_diff_multi;
use client_core::sql_diff::parse_schema_template;
use client_core::upgrade_strategy::UpgradeStrategy;
use client_core::utils::archive::{self, ArchiveFormat};
use rust_i18n::t;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::sleep;
use tracing::{debug, error, info, warn};

/// 创建 DockerManager（统一处理 config_file 和 project_name）
///
/// # 参数
/// - `config_file`: 可选的自定义 docker-compose 配置文件路径
/// - `project_name`: 可选的 docker-compose 项目名称
///
/// # 返回
/// 返回配置好的 DockerManager Arc 引用
fn create_docker_manager(
    configured: &Arc<DockerManager>,
    config_file: &Option<PathBuf>,
    project_name: &Option<String>,
) -> Result<Arc<DockerManager>> {
    docker_service::select_docker_manager(configured, config_file.clone(), project_name.clone())
}

/// A package root is independent of the location of the operator's secrets file.
/// Archive extraction currently supports the canonical package compose only;
/// reject unsupported overrides before stopping or replacing any deployment.
struct DeploymentContext {
    manager: Arc<DockerManager>,
    package_root: PathBuf,
}

impl DeploymentContext {
    fn new(
        configured: &Arc<DockerManager>,
        config_file: &Option<PathBuf>,
        project_name: &Option<String>,
    ) -> Result<Self> {
        let manager = create_docker_manager(configured, config_file, project_name)?;
        let package_root = absolute_deployment_path(Path::new("docker"))?;
        Self::validate_paths(
            manager.get_compose_file(),
            manager.get_env_file(),
            &package_root,
        )?;
        Ok(Self {
            manager,
            package_root,
        })
    }

    fn validate_paths(compose: &Path, env: &Path, package_root: &Path) -> Result<()> {
        if absolute_deployment_path(compose)? != package_root.join("docker-compose.yml") {
            anyhow::bail!(
                "Automatic package deployment only supports {}/docker-compose.yml; custom Compose overrides cannot safely be applied by this package extractor",
                package_root.display()
            );
        }
        if absolute_deployment_path(env)? == package_root.join("docker-compose.yml") {
            anyhow::bail!("The selected environment file must not be the package Compose file");
        }
        Ok(())
    }
}

fn absolute_deployment_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// All selected environment aliases must resolve before stopping services.
/// The shared transaction protects both the alias and its target in place.
fn validate_offline_env_aliases(env_path: &Path, _package_root: &Path) -> Result<()> {
    let selected = absolute_deployment_path(env_path)?;
    for ancestor in selected.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                fs::canonicalize(ancestor).with_context(|| {
                    format!(
                        "Offline environment alias must resolve before stopping services: {}",
                        ancestor.display(),
                    )
                })?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).context("Failed to inspect the selected environment path");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn read_package_env_defaults(path: &Path) -> Result<String> {
    crate::utils::read_archive_entries(path, &[".env"])?
        .remove(".env")
        .map(String::from_utf8)
        .transpose()
        .context("Package .env is not valid UTF-8")
        .map(|value| value.unwrap_or_default())
}

/// 离线完整包在停止旧服务前必须能提供全部库表模板（多库清单，Fail Fast）。
/// 每个清单文件恰好一份、内容通过 parse_schema_template 校验（唯一 USE + 非空表集）。
fn validate_offline_archive_sql(archive_path: &Path) -> Result<()> {
    let manifest_bytes =
        crate::utils::read_archive_entries(archive_path, &["config/mysql-schema-manifest.json"])?
            .remove("config/mysql-schema-manifest.json");
    let manifest = manifest_bytes
        .map(|bytes| -> Result<_> {
            let text =
                String::from_utf8(bytes).context("Offline schema manifest is not valid UTF-8")?;
            client_core::mysql_manifest::parse_schema_manifest(&text)
        })
        .transpose()?;
    let expected: Vec<PathBuf> = match manifest.as_ref() {
        Some(manifest) => manifest
            .schemas
            .iter()
            .map(|schema| PathBuf::from(&schema.path))
            .collect(),
        None => {
            let mut names = vec!["docker-compose.yml"];
            names.extend(sql::OPTIONAL_SCHEMA_SQL_FILES.iter().copied());
            let entries = crate::utils::read_archive_entries(archive_path, &names)?;
            let compose = entries
                .get("docker-compose.yml")
                .map(|bytes| std::str::from_utf8(bytes))
                .transpose()
                .context("Offline Compose file is not valid UTF-8")?;
            crate::utils::legacy_schema::schema_paths(compose, |path| entries.contains_key(path))?
                .into_iter()
                .map(PathBuf::from)
                .collect()
        }
    };
    let is_target = |path: &Path| -> Option<usize> { expected.iter().position(|e| e == path) };

    let mut found: Vec<Option<String>> = vec![None; expected.len()];
    let mut record = |path: &Path, content: String| -> Result<()> {
        if let Some(index) = is_target(path) {
            if found[index].is_some() {
                return Err(anyhow::anyhow!(
                    "Duplicate {} in offline archive",
                    expected[index].display()
                ));
            }
            found[index] = Some(content);
        }
        Ok(())
    };

    match archive::detect_format_by_magic(archive_path)? {
        ArchiveFormat::Zip => {
            let file = fs::File::open(archive_path)?;
            let mut zip = zip::ZipArchive::new(file)?;
            for idx in 0..zip.len() {
                let mut entry = zip.by_index(idx)?;
                let raw_path = entry
                    .enclosed_name()
                    .ok_or_else(|| anyhow::anyhow!("Unsafe archive entry: {}", entry.name()))?;
                let path = raw_path
                    .strip_prefix("docker")
                    .unwrap_or(raw_path.as_ref())
                    .to_path_buf();
                if is_target(&path).is_some() {
                    let mut content = String::new();
                    entry.read_to_string(&mut content)?;
                    record(&path, content)?;
                }
            }
        }
        ArchiveFormat::TarGz => {
            let file = fs::File::open(archive_path)?;
            let decoder = flate2::read::GzDecoder::new(file);
            let mut tar = tar::Archive::new(decoder);
            for entry in tar.entries()? {
                let mut entry = entry?;
                let raw_path = entry.path()?.to_path_buf();
                let path = raw_path
                    .strip_prefix("docker")
                    .unwrap_or(raw_path.as_ref())
                    .to_path_buf();
                if is_target(&path).is_some() {
                    let mut content = String::new();
                    entry.read_to_string(&mut content)?;
                    record(&path, content)?;
                }
            }
        }
    }

    for (template_path, content) in expected.iter().zip(found) {
        let content = content.ok_or_else(|| {
            anyhow::anyhow!("Offline archive is missing {}", template_path.display())
        })?;
        let template = parse_schema_template(&content)
            .with_context(|| format!("Invalid schema template {}", template_path.display()))?;
        if let Some(manifest) = manifest.as_ref()
            && let Some(schema) = manifest
                .schemas
                .iter()
                .find(|schema| Path::new(&schema.path) == template_path.as_path())
            && template.database != schema.database
        {
            anyhow::bail!(
                "Offline schema {} USE does not match its manifest database",
                template_path.display()
            );
        }
    }
    Ok(())
}

/// 更新配置文件中的版本号与镜像交付通道并持久化
///
/// 使用 Arc::make_mut 来获取可变引用，如果 Arc 有多个引用会自动克隆
///
/// # 参数
/// - `config`: 应用配置的可变 Arc 引用
/// - `version`: 新的版本号字符串
/// - `channel`: 刚刚成功部署所用的镜像交付通道
///
/// # 错误
/// 如果保存配置文件失败会返回错误
fn update_config_version(
    config: &mut Arc<client_core::config::AppConfig>,
    config_path: &Path,
    version: &str,
    channel: client_core::config::DockerChannel,
) -> Result<()> {
    let config_mut = Arc::make_mut(config);
    config_mut.write_docker_versions(version.to_string());
    // 版本与通道必须一起落盘：只记版本会让下一次 `prepare_services` 沿用上一条命令的通道，
    // 而两条通道对"镜像从哪来"的要求相反。
    config_mut.write_docker_channel(channel);

    config_mut
        .save_to_file(config_path)
        .context(t!("auto_upgrade_deploy.save_config_failed"))?;

    info!(
        version = version,
        channel = channel.as_str(),
        "✅ Updated and saved the version in configuration file"
    );
    Ok(())
}

/// 把本次命令的镜像交付通道写进配置（内存与磁盘），供紧随其后的 `prepare_services` 读取。
///
/// 必须停在停服/替包之前：`prepare_services` 用配置状态决定"加载包内 tar"还是"按 Compose
/// 引用从仓库取镜像"，沿用上一条命令的记录会让本次命令自带的包被无视（胖包的 tar 不加载，
/// 瘦包则去找并不存在的 tar）。版本号不在这里写 —— 部署失败回滚后机器跑的还是旧版本。
fn record_deployment_channel(
    app: &mut CliApp,
    channel: client_core::config::DockerChannel,
) -> Result<()> {
    let config_mut = Arc::make_mut(&mut app.config);
    config_mut.write_docker_channel(channel);
    config_mut
        .save_to_file(&app.config_path)
        .context(t!("auto_upgrade_deploy.save_config_failed"))?;
    info!(
        "📡 Image delivery channel for this deployment: {channel}",
        channel = channel.as_str()
    );
    Ok(())
}

async fn wait_for_mysql_connection(compose_path: &Path, env_path: &Path) -> Result<MySqlExecutor> {
    let compose = compose_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Compose path is not valid UTF-8"))?;
    let env = env_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Compose env path is not valid UTF-8"))?;
    // root 管理连接：多库 Live Diff 需要建库/授权与跨库 DDL 权限（应用账号不具备）
    let config = MySqlConfig::for_container_admin(Some(compose), Some(env))
        .await
        .context("Failed to resolve MySQL admin connection from Compose")?;
    let executor = MySqlExecutor::new(config);
    let timeout = Duration::from_secs(sql::MYSQL_READY_TIMEOUT);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_error = "no connection attempt completed".to_string();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::anyhow!(
                "MySQL was not connectable within {}s: {last_error}",
                timeout.as_secs()
            ));
        }
        let attempt_timeout = remaining.min(Duration::from_secs(10));
        match tokio::time::timeout(attempt_timeout, executor.test_connection()).await {
            Ok(Ok(())) => return Ok(executor),
            Ok(Err(error)) => {
                last_error = crate::format_error_with_env(&anyhow::Error::new(error), env_path)
            }
            Err(_) => last_error = "connection attempt timed out".to_string(),
        }
        debug!(error = %last_error, "Waiting for MySQL to accept SQL connections");
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        sleep(remaining.min(Duration::from_secs(2))).await;
    }
}

struct StagedDeployment<'a> {
    had_existing_compose: bool,
    target_version: &'a str,
    /// 本次部署用的镜像交付通道；成功后与版本号一起写回配置（§5.1：这是必须持久化的部署事实，
    /// 不能让 `prepare_services` 靠 `docker/images` 目录是否存在来猜）。
    channel: client_core::config::DockerChannel,
    database_starting: bool,
    replacement: Option<&'a mut crate::utils::package_replace::PackageReplacement>,
}

async fn run_staged_deployment(
    app: &mut CliApp,
    frontend_port: Option<u16>,
    config_file: Option<PathBuf>,
    project_name: Option<String>,
    context: &DeploymentContext,
    staged: &mut StagedDeployment<'_>,
) -> Result<()> {
    // 部署前校验迁移计划：manifest v1（解析+结构+文件校验）或 legacy 固定清单
    // （缺文件/解析失败即 Fail Fast）；顺带收集库名供配置预检校验应用连接目标
    let migration_plan = resolve_migration_plan(&context.package_root)?;
    let (manifest, template_databases) = match &migration_plan {
        MigrationPlan::Manifest(manifest) => (Some(manifest), manifest.database_names()),
        MigrationPlan::Legacy => (
            None,
            crate::utils::legacy_schema::disk_templates(
                &context.package_root,
                context.manager.get_compose_file(),
            )?
            .into_iter()
            .map(|template| template.database)
            .collect(),
        ),
    };

    let docker_manager = &context.manager;
    docker_manager.invalidate_compose_config_cache();

    // C01/C03/C04: 候选 Compose + 合并后 .env 的预检（启动 mysql、修改数据库之前的最后一道闸）：
    // 必填键非空、应用连接与 manifest 逐条映射一致（legacy 则按约定键）、
    // 宿主产物完整 + 交付清单 hash（失败只报键名/库名/路径，不含任何凭据）
    let delivery = load_delivery_manifest(&context.package_root)?;
    client_core::container::preflight::preflight_deploy_config_at(
        docker_manager.get_compose_file(),
        docker_manager.get_env_file(),
        &context.package_root,
        &template_databases,
        manifest.map(std::convert::AsRef::as_ref),
        delivery.as_ref(),
    )
    .context("Deployment configuration preflight failed")?;
    if let Some(manifest) = manifest {
        client_core::container::preflight::validate_initdb_mount_contract_at(
            docker_manager.get_compose_file(),
            &context.package_root,
            manifest,
        )
        .context("Candidate compose violates the initdb mount contract")?;
    }

    if staged.had_existing_compose {
        // stop_docker_services_and_wait 在没有运行容器时可能跳过 down；这里清理旧的已停止容器。
        docker_manager
            .stop_services()
            .await
            .context("Failed to remove stopped containers from the previous deployment")?;
    }
    docker_service::prepare_docker_services(app, frontend_port, config_file.clone(), project_name)
        .await?;
    // prepare_docker_services may update .env (frontend port).
    docker_manager.invalidate_compose_config_cache();

    let mysql_stage = docker_manager.get_service_dependency_closure("mysql")?;
    let all_services = docker_manager.get_compose_service_names().await?;
    info!("▶️ Starting MySQL and its Compose dependencies...");
    // MySQL initdb can alter data before Live Diff; from this boundary onward
    // retain package recovery files instead of automatically rolling files back.
    if let Some(replacement) = staged.replacement.as_deref_mut() {
        replacement.mark_database_starting()?;
    }
    staged.database_starting = true;
    docker_manager
        .up_services(&["mysql".to_string()], false)
        .await?;
    let mysql_id_before = docker_manager.get_service_container_id("mysql").await?;
    let executor = wait_for_mysql_connection(
        docker_manager.get_compose_file(),
        docker_manager.get_env_file(),
    )
    .await?;

    // MySQL decides whether initdb/seeds apply from the actual data volume.
    // Once it is connectable, always perform idempotent bootstrap/Live Diff:
    // an empty host directory or a custom data mount cannot justify skipping it.
    info!("🔄 MySQL is connectable; applying live schema differences before applications start");
    execute_sql_diff_upgrade(&executor, &context.package_root, &[]).await?;

    let startup_layers = docker_manager.get_compose_startup_layers(&mysql_stage)?;
    for layer in startup_layers {
        info!(services = %layer.join(", "), "▶️ Starting next Compose dependency layer...");
        docker_manager
            .up_services_without_dependencies(&layer, true)
            .await?;
        docker_manager
            .wait_for_compose_services_ready(
                &layer,
                Duration::from_secs(client_core::constants::timeout::HEALTH_CHECK_TIMEOUT),
            )
            .await?;
    }

    let mysql_id_after = docker_manager.get_service_container_id("mysql").await?;
    if mysql_id_before != mysql_id_after {
        return Err(anyhow::anyhow!(
            "MySQL container changed while starting application services; refusing to mark deployment successful"
        ));
    }

    let mut all_service_names: Vec<String> = all_services.into_iter().collect();
    all_service_names.sort();
    docker_manager
        .wait_for_compose_services_ready(
            &all_service_names,
            Duration::from_secs(client_core::constants::timeout::HEALTH_CHECK_TIMEOUT),
        )
        .await?;
    let health_checker = HealthChecker::new(docker_manager.clone());
    health_checker
        .wait_for_services_ready(Duration::from_secs(
            client_core::constants::timeout::HEALTH_CHECK_INTERVAL,
        ))
        .await
        .context("Docker services did not become healthy after MySQL migration")?;

    let app_config_path = app.config_path.clone();
    update_config_version(
        &mut app.config,
        &app_config_path,
        staged.target_version,
        staged.channel,
    )?;
    info!("✅ Deployment completed after MySQL migration and service health checks");
    Ok(())
}

/// 迁移计划：包内 mysql-schema-manifest.json（v1 契约）或 legacy 固定清单
enum MigrationPlan {
    Manifest(Box<client_core::mysql_manifest::SchemaManifest>),
    Legacy,
}

/// 解析迁移计划：manifest 存在 → 解析 + 结构校验 + 文件校验（Fail Fast，
/// 不降级到扫描 SQL）；不存在 → legacy。`docker_root` 为包内 docker/ 目录。
fn resolve_migration_plan(docker_root: &Path) -> Result<MigrationPlan> {
    let manifest_relative = Path::new(sql::SCHEMA_MANIFEST_PATH)
        .strip_prefix("docker")
        .unwrap_or(Path::new(sql::SCHEMA_MANIFEST_PATH));
    let manifest_path = docker_root.join(manifest_relative);
    if !manifest_path.exists() {
        info!("📦 No mysql-schema-manifest.json in package; using legacy fixed schema list");
        return Ok(MigrationPlan::Legacy);
    }
    let text = fs::read_to_string(&manifest_path)
        .with_context(|| format!("Failed to read {}", manifest_path.display()))?;
    let manifest = client_core::mysql_manifest::parse_schema_manifest(&text)
        .with_context(|| format!("Invalid {}", manifest_path.display()))?;
    client_core::mysql_manifest::validate_manifest_files(&manifest, docker_root)
        .context("mysql-schema-manifest references invalid files")?;
    info!(
        databases = ?manifest.database_names(),
        schemas = manifest.schemas.len(),
        "📦 mysql-schema-manifest v1 loaded"
    );
    Ok(MigrationPlan::Manifest(Box::new(manifest)))
}

fn parse_manual_schema_files(
    files: &[PathBuf],
) -> Result<Vec<(PathBuf, String, client_core::sql_diff::SchemaTemplate)>> {
    let mut seen_databases: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();
    let mut parsed = Vec::with_capacity(files.len());
    for path in files {
        if !path.is_file() {
            anyhow::bail!("Manual schema SQL file not found: {}", path.display());
        }
        let sql = fs::read_to_string(path)
            .with_context(|| format!("Failed to read manual schema SQL file {}", path.display()))?;
        let template = parse_schema_template(&sql)
            .with_context(|| format!("Invalid manual schema SQL file {}", path.display()))?;
        if let Some(previous) = seen_databases.insert(template.database.clone(), path.clone()) {
            anyhow::bail!(
                "Manual schema SQL files target the same database `{}`: {} and {}",
                template.database,
                previous.display(),
                path.display()
            );
        }
        parsed.push((path.clone(), sql, template));
    }
    Ok(parsed)
}

fn validate_manual_schema_files(files: &[PathBuf]) -> Result<()> {
    let parsed = parse_manual_schema_files(files)?;
    info!(
        files = parsed.len(),
        databases = ?parsed
            .iter()
            .map(|(_, _, template)| template.database.as_str())
            .collect::<Vec<_>>(),
        "Manual schema SQL files validated"
    );
    Ok(())
}

/// 读取包内交付清单（DELIVERY_MANIFEST.json v1）。
/// 文件不存在 → None（legacy 包）；存在但损坏/不支持 → Fail Fast。
fn load_delivery_manifest(
    docker_root: &Path,
) -> Result<Option<client_core::container::preflight::DeliveryManifest>> {
    let relative = Path::new(sql::DELIVERY_MANIFEST_PATH)
        .strip_prefix("docker")
        .unwrap_or(Path::new(sql::DELIVERY_MANIFEST_PATH));
    let path = docker_root.join(relative);
    if !path.exists() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let delivery = client_core::container::preflight::parse_delivery_manifest(&text)
        .with_context(|| format!("Invalid {}", path.display()))?;
    Ok(Some(delivery))
}

/// 停止旧服务前的候选包预检（P1#3）：直接读取已下载/本地归档的少量条目
/// （compose / .env / schema manifest / 交付清单 / 关键 schema / 组件产物），
/// 不重复下载大包、不整包预解压。新增必填键缺失、坏清单、patch 缺关键
/// schema、连接映射错误都在停止旧服务之前失败（旧服务保持运行）。
fn preflight_candidate_package_at(
    archive_path: &Path,
    is_patch: bool,
    user_env_path: &Path,
) -> Result<()> {
    preflight_candidate_package_with_compose_at(archive_path, is_patch, user_env_path, None, &[])
}

fn preflight_candidate_package_with_compose_at(
    archive_path: &Path,
    is_patch: bool,
    user_env_path: &Path,
    current_compose: Option<&Path>,
    changed_paths: &[String],
) -> Result<()> {
    crate::utils::legacy_schema::validate_changed_paths(changed_paths)?;
    if is_patch && archive::detect_format_by_magic(archive_path)? != ArchiveFormat::Zip {
        anyhow::bail!(
            "Incremental package application requires ZIP; use a full package for TAR.GZ archives"
        );
    }
    let base_names = [
        "docker-compose.yml",
        ".env",
        "config/mysql-schema-manifest.json",
        "DELIVERY_MANIFEST.json",
    ];
    let entries =
        crate::utils::read_archive_entries(archive_path, &base_names).with_context(|| {
            format!(
                "Failed to read candidate package entries from {}",
                archive_path.display()
            )
        })?;

    let legacy_patch = is_patch
        && !entries.contains_key("config/mysql-schema-manifest.json")
        && !entries.contains_key("DELIVERY_MANIFEST.json");
    let compose_text = match entries.get("docker-compose.yml") {
        Some(bytes) => String::from_utf8(bytes.clone())
            .context("candidate package docker-compose.yml is not valid UTF-8")?,
        None if legacy_patch => {
            if !crate::utils::legacy_schema::can_retain("docker-compose.yml", changed_paths) {
                anyhow::bail!("Legacy patch changes Compose but does not include its replacement");
            }
            let path = current_compose.context(
                "Legacy patch without Compose requires the selected current Compose file",
            )?;
            fs::read_to_string(path)
                .with_context(|| format!("Failed to read current Compose {}", path.display()))?
        }
        None => anyhow::bail!("candidate package has no docker-compose.yml"),
    };

    // 合并 env：用户现值完全保留 + 包内默认补键；解析走与运行时相同的
    // Compose env-file 解析器（引号/行内注释/插值-未定义为空/优先级，F03）
    let user_env = match fs::read_to_string(user_env_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to read selected environment file {}",
                    user_env_path.display()
                )
            });
        }
    };
    let package_env = entries
        .get(".env")
        .map(|bytes| String::from_utf8(bytes.clone()))
        .transpose()
        .context("Candidate package .env is not valid UTF-8")?
        .unwrap_or_default();
    let values = client_core::container::preflight::compose_env_values_from_text(
        &crate::utils::env_merge::merge_env_contents(&user_env, &package_env)?,
    )?;

    let missing =
        client_core::container::preflight::missing_required_env_keys(&compose_text, &values)?;
    if !missing.is_empty() {
        return Err(anyhow::anyhow!(
            "candidate package requires environment keys that are missing or empty: {missing:?}; \
             define them in the selected environment file before upgrading"
        ));
    }

    // schema manifest：存在即必须可解析且引用文件都在归档内（不降级、不扫描 SQL）
    let manifest = match entries.get("config/mysql-schema-manifest.json") {
        Some(bytes) => {
            let text = String::from_utf8(bytes.clone())
                .context("mysql-schema-manifest.json is not valid UTF-8")?;
            let manifest = client_core::mysql_manifest::parse_schema_manifest(&text)
                .context("candidate package carries an invalid mysql-schema-manifest")?;
            let referenced = manifest.referenced_paths();
            let refs: Vec<&str> = referenced.iter().map(String::as_str).collect();
            let ref_entries = crate::utils::read_archive_entries(archive_path, &refs)?;
            for path in &refs {
                let bytes = ref_entries.get(*path).ok_or_else(|| {
                    anyhow::anyhow!(
                        "mysql-schema-manifest references {path}, missing from the package"
                    )
                })?;
                if bytes.is_empty() {
                    return Err(anyhow::anyhow!(
                        "mysql-schema-manifest references {path}, but the package entry is empty"
                    ));
                }
            }
            client_core::container::preflight::validate_application_connections(
                &compose_text,
                &values,
                &manifest,
            )
            .context("candidate package connection mapping does not match the migration targets")?;
            client_core::container::preflight::validate_initdb_mount_contract(
                &compose_text,
                &manifest,
            )
            .context("candidate package initdb mount contract is violated")?;
            Some(manifest)
        }
        None => {
            let optional =
                crate::utils::read_archive_entries(archive_path, sql::OPTIONAL_SCHEMA_SQL_FILES)?;
            let paths = crate::utils::legacy_schema::schema_paths(Some(&compose_text), |path| {
                optional.contains_key(path)
                    || (legacy_patch
                        && current_compose
                            .and_then(Path::parent)
                            .is_some_and(|root| root.join(path).exists()))
            })?;
            let names: Vec<&str> = paths.iter().map(String::as_str).collect();
            let schemas = crate::utils::read_archive_entries(archive_path, &names)?;
            // A legacy patch may retain Compose, but never retain a stale schema.
            let templates = crate::utils::legacy_schema::parse_templates(&paths, |path| {
                let bytes = schemas.get(path).ok_or_else(|| {
                    anyhow::anyhow!("candidate package is missing required schema file {path}")
                })?;
                String::from_utf8(bytes.clone()).map_err(Into::into)
            })?;
            let databases = templates
                .into_iter()
                .map(|template| template.database)
                .collect::<Vec<_>>();
            client_core::container::preflight::validate_local_db_targets(&values, &databases)?;
            None
        }
    };
    let _ = manifest;

    // 交付清单：存在即校验（hash + release 身份 + 架构一致）
    let mut delivery = None;
    if let Some(bytes) = entries.get("DELIVERY_MANIFEST.json") {
        let text = String::from_utf8(bytes.clone())
            .context("DELIVERY_MANIFEST.json is not valid UTF-8")?;
        let parsed = client_core::container::preflight::parse_delivery_manifest(&text)
            .context("candidate package carries an invalid DELIVERY_MANIFEST")?;
        let mut needed: Vec<String> = parsed.mysql.files.keys().cloned().collect();
        needed.extend(
            parsed
                .components
                .values()
                .flat_map(|component| component.artifacts.keys().cloned()),
        );
        needed.push(parsed.compose.path.clone());
        let refs: Vec<&str> = needed.iter().map(String::as_str).collect();
        let delivery_entries = crate::utils::read_archive_entries(archive_path, &refs)?;
        client_core::container::preflight::verify_delivery_against_entries(
            &parsed,
            &delivery_entries,
            Some(crate::docker_service::get_system_architecture().as_str()),
        )
        .context("candidate package contents do not match its DELIVERY_MANIFEST")?;
        delivery = Some(parsed);
    }

    // 组件产物挂载存在性：候选 compose 挂载引用的组件路径必须在归档内
    let component_roots: Vec<String> = delivery
        .as_ref()
        .map(|parsed| {
            let mut roots: Vec<String> = parsed
                .components
                .values()
                .flat_map(|component| {
                    component
                        .artifacts
                        .keys()
                        .map(|path| path.split('/').next().unwrap_or(path).to_string())
                })
                .collect();
            roots.sort();
            roots.dedup();
            roots
        })
        .unwrap_or_else(|| vec!["im-app".to_string(), "repo-collab-app".to_string()]);
    let mounts = client_core::container::preflight::collect_bind_mount_sources(&compose_text)?;
    let component_mounts: Vec<String> = mounts
        .into_iter()
        .filter(|source| {
            component_roots
                .iter()
                .any(|root| source == root || source.starts_with(&format!("{root}/")))
        })
        .collect();
    if !component_mounts.is_empty() {
        let refs: Vec<&str> = component_mounts.iter().map(String::as_str).collect();
        let mount_entries = crate::utils::read_archive_entries(archive_path, &refs)?;
        for source in &component_mounts {
            // 文件形态（叶子含扩展名）要求精确条目；目录形态允许 files-only 归档
            //（无显式目录条目，仅有 prefix/file 后代）
            let looks_like_file = source
                .rsplit('/')
                .next()
                .is_some_and(|leaf| leaf.contains('.'));
            let present = mount_entries.contains_key(source.as_str())
                || (!looks_like_file && crate::utils::archive_contains(archive_path, source)?);
            let retained = legacy_patch
                && crate::utils::legacy_schema::can_retain(source, changed_paths)
                && current_compose
                    .and_then(Path::parent)
                    .is_some_and(|root| root.join(source).exists());
            if !present && !retained {
                return Err(anyhow::anyhow!(
                    "candidate compose mounts '{source}' but the candidate deployment does not contain it"
                ));
            }
        }
    }

    if legacy_patch {
        // Directory presence alone is insufficient: operations may remove a
        // required child while leaving siblings available in the patch.
        let required = crate::utils::legacy_schema::component_entrypoints(&compose_text)?;
        let entries = crate::utils::read_archive_entries(archive_path, &required)?;
        for path in required {
            if entries.get(path).is_some_and(Vec::is_empty) {
                anyhow::bail!("Legacy patch supplies an empty component file {path}");
            }
            let supplied = entries.contains_key(path);
            let retained = crate::utils::legacy_schema::can_retain(path, changed_paths)
                && current_compose.and_then(Path::parent).is_some_and(|root| {
                    fs::metadata(root.join(path))
                        .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
                });
            if !supplied && !retained {
                anyhow::bail!("Legacy patch candidate is missing required component file {path}");
            }
        }
    }

    info!(
        archive = %archive_path.display(),
        "✅ Candidate package preflight passed (required keys, schema manifest, connections, delivery, artifacts)"
    );
    Ok(())
}

/// 在线升级的候选包预检包装：解析策略对应本地包路径并执行归档预检
fn preflight_candidate_package(
    app: &CliApp,
    strategy: &UpgradeStrategy,
    user_env_path: &Path,
    current_compose: &Path,
) -> Result<()> {
    let Some(path) = docker_service::package_path_for_strategy(app, strategy)? else {
        return Ok(());
    };
    if !path.exists() {
        return Err(anyhow::anyhow!(
            "upgrade package is not available after download: {}",
            path.display()
        ));
    }
    let changed_paths = match strategy {
        UpgradeStrategy::PatchUpgrade { patch_info, .. } => patch_info.get_changed_files(),
        _ => Vec::new(),
    };
    let is_patch = matches!(strategy, UpgradeStrategy::PatchUpgrade { .. });
    preflight_candidate_package_with_compose_at(
        &path,
        is_patch,
        user_env_path,
        Some(current_compose),
        &changed_paths,
    )
}

/// 停止旧服务前的当前配置预检（C01）：必填键、库目标/连接映射、宿主产物完整性。
/// 路径来自最终选定的 DockerManager（--config / 项目配置覆盖生效，F06）。
/// 候选新包的同一预检在解压后、修改数据库前由 `run_staged_deployment` 再执行一次。
fn preflight_current_config(
    compose_path: &Path,
    env_path: &Path,
    docker_root: &Path,
) -> Result<()> {
    if !compose_path.is_file() {
        return Ok(());
    }
    let plan = resolve_migration_plan(docker_root)?;
    let (manifest, template_databases) = match &plan {
        MigrationPlan::Manifest(manifest) => (Some(manifest), manifest.database_names()),
        MigrationPlan::Legacy => (
            None,
            crate::utils::legacy_schema::disk_templates(docker_root, compose_path)?
                .into_iter()
                .map(|template| template.database)
                .collect(),
        ),
    };
    let delivery = load_delivery_manifest(docker_root)?;
    client_core::container::preflight::preflight_deploy_config_at(
        compose_path,
        env_path,
        docker_root,
        &template_databases,
        manifest.map(std::convert::AsRef::as_ref),
        delivery.as_ref(),
    )
    .context("Configuration preflight failed before stopping services")
}

/// Immutable in-memory snapshot of the selected operator environment.
/// Capture before stopping services; apply package defaults or restore the
/// original contents atomically to the same file, without secrets backup files.
#[cfg(test)]
struct OnlineEnvPreserve {
    env_path: PathBuf,
    preserved: Option<String>,
    permissions: Option<fs::Permissions>,
}

#[cfg(test)]
impl OnlineEnvPreserve {
    fn capture(env_path: &Path) -> Result<Self> {
        let preserved = match fs::read_to_string(env_path) {
            Ok(contents) => Some(contents),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && fs::symlink_metadata(env_path).is_err() =>
            {
                None
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Failed to preserve selected environment file {}",
                        env_path.display()
                    )
                });
            }
        };
        let permissions = if preserved.is_some() {
            Some(fs::metadata(env_path)?.permissions())
        } else {
            None
        };
        Ok(Self {
            env_path: env_path.to_path_buf(),
            preserved,
            permissions,
        })
    }

    fn merge_defaults(&self, defaults: &str) -> Result<()> {
        let merged = crate::utils::env_merge::merge_env_contents(
            self.preserved.as_deref().unwrap_or_default(),
            defaults,
        )?;
        crate::utils::env_merge::write_env_contents(
            &self.env_path,
            &merged,
            self.permissions.clone(),
        )
    }

    fn restore(&self) -> Result<()> {
        if let Some(contents) = self.preserved.as_ref() {
            crate::utils::env_merge::write_env_contents(
                &self.env_path,
                contents,
                self.permissions.clone(),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn env_snapshot_for_strategy(
    strategy: &UpgradeStrategy,
    env_path: &Path,
) -> Result<Option<OnlineEnvPreserve>> {
    match strategy {
        UpgradeStrategy::NoUpgrade { .. } => Ok(None),
        _ => OnlineEnvPreserve::capture(env_path).map(Some),
    }
}

/// 仅同步 MySQL 库表结构：复用当前已安装的 `docker/` 包内 schema 模板和
/// `execute_sql_diff_upgrade` 的 bootstrap → 授权 → Live Diff → 校验流程，
/// 不下载/解压/替换部署包，也不重启应用服务。
async fn run_sync_mysql(
    app: &mut CliApp,
    sql_files: Vec<PathBuf>,
    config_file: Option<PathBuf>,
    project_name: Option<String>,
) -> Result<()> {
    let context = DeploymentContext::new(&app.docker_manager, &config_file, &project_name)?;
    let docker_manager = &context.manager;
    if !docker_manager.get_compose_file().is_file() {
        anyhow::bail!(
            "No deployed Compose file found at {}; run a deployment first",
            docker_manager.get_compose_file().display()
        );
    }
    if !context.package_root.is_dir() {
        anyhow::bail!(
            "Deployment package directory not found: {}",
            context.package_root.display()
        );
    }
    if !docker_manager.get_env_file().is_file() {
        anyhow::bail!(
            "Deployment environment file not found: {}",
            docker_manager.get_env_file().display()
        );
    }
    // 先校验目标 schema 来源，缺文件或模板损坏时不要触碰 MySQL。
    if sql_files.is_empty() {
        resolve_migration_plan(&context.package_root)
            .context("Currently installed schema templates are invalid or incomplete")?;
    } else {
        validate_manual_schema_files(&sql_files)?;
    }
    info!(
        installed_version = %app.config.get_docker_versions(),
        package_root = %context.package_root.display(),
        manual_sql_files = ?sql_files.iter().map(|path| path.display().to_string()).collect::<Vec<_>>(),
        "Synchronizing MySQL schema for the currently installed deployment"
    );
    warn!(
        "Schema synchronization runs DDL against the live MySQL service and does not stop application services; back up the database before running and prefer a low-traffic window"
    );
    docker_manager.invalidate_compose_config_cache();
    match docker_manager.get_service_container_id("mysql").await {
        Ok(container_id) => info!(
            container_id = %container_id,
            "MySQL service is already running; reusing the existing container"
        ),
        Err(_) => {
            info!("MySQL service is not running; starting mysql and its dependencies...");
            docker_manager
                .up_services(&["mysql".to_string()], false)
                .await
                .context("Failed to start MySQL service for schema synchronization")?;
        }
    }
    let executor = wait_for_mysql_connection(
        docker_manager.get_compose_file(),
        docker_manager.get_env_file(),
    )
    .await
    .context("MySQL did not become connectable for schema synchronization")?;
    info!(
        package_root = %context.package_root.display(),
        "Applying MySQL schema differences; application services are left running"
    );
    execute_sql_diff_upgrade(&executor, &context.package_root, &sql_files).await?;
    info!(
        "✅ MySQL schema synchronization completed; diagnostic report: {}/{}",
        sql::TEMP_SQL_DIR,
        sql::MIGRATION_REPORT_FILE
    );
    Ok(())
}

/// 运行自动升级部署相关命令的统一入口
pub async fn handle_auto_upgrade_deploy_command(
    app: &mut CliApp,
    cmd: AutoUpgradeDeployCommand,
) -> Result<()> {
    match cmd {
        AutoUpgradeDeployCommand::Run {
            port,
            config,
            project,
            force_full,
        } => {
            info!("🚀 Starting auto-upgrade deployment...");
            run_auto_upgrade_deploy(app, port, config, project, force_full).await
        }
        AutoUpgradeDeployCommand::RegistryDeploy {
            port,
            config,
            project,
            force_full,
        } => {
            info!("🚀 Starting registry (slim) deployment...");
            run_registry_deploy(app, port, config, project, force_full).await
        }
        AutoUpgradeDeployCommand::Status => {
            info!("Show auto-upgrade deployment status");
            show_status(app).await
        }
        AutoUpgradeDeployCommand::SyncMysql {
            sql_files,
            config,
            project,
        } => {
            info!("🔄 Starting MySQL schema synchronization (no redeploy)...");
            run_sync_mysql(app, sql_files, config, project).await
        }
        AutoUpgradeDeployCommand::OfflineDeploy {
            archive,
            version,
            port,
            config,
            project,
        } => {
            info!("📦 Starting offline deployment...");
            run_offline_deploy(app, archive, version, port, config, project).await
        }
    }
}

/// Record the version of the package being deployed, rather than the version
/// advertised by a server that may be behind the installed deployment.
fn deployment_target_version(strategy: &UpgradeStrategy, deployed_version: &str) -> String {
    match strategy {
        UpgradeStrategy::FullUpgrade { target_version, .. }
        | UpgradeStrategy::PatchUpgrade { target_version, .. } => target_version.to_string(),
        UpgradeStrategy::NoUpgrade { .. } => deployed_version.to_owned(),
    }
}

/// 本次部署应当记进配置的镜像交付通道。
///
/// 没有包可换（清单上的版本本机已经装着）时不能改成命令自带的那条通道：磁盘上的产物仍属于
/// 本机上次部署用的通道，翻过去会让下一次部署按错误的通道取镜像。危险方向是真实的——
/// 瘦通道换包时会清掉历史 tar，此后 `Images` 记录连 `docker/images` 目录都找不到。
fn channel_to_record(
    package_path: Option<&Path>,
    requested: client_core::config::DockerChannel,
    recorded: client_core::config::DockerChannel,
) -> client_core::config::DockerChannel {
    if package_path.is_some() {
        requested
    } else {
        recorded
    }
}

/// 按候选包自身判定镜像交付通道：`docker/images/` 里带镜像 tar → 离线全量通道，
/// 否则为瘦（registry）通道。
///
/// 判定对象是**包的固有内容**而不是机器历史状态，不违反"通道必须显式记录、不许
/// 靠 `docker/images` 目录嗅探"的约束（那约束针对的是已部署机器的目录）。offline
/// 包可能是任一通道的交付物，记账必须跟包走：瘦包被记成 images 后，下次
/// `auto-upgrade-deploy run` 会选 full 清单并按离线 tar 加载，报
/// `No image files found`（2026-10-26 beta slim 0.0.136 发布实测踩中）。
///
/// 归档读不开时保守回退 images（与既有行为一致）；调用点在预检之后，包必然可读。
fn offline_package_channel(archive_path: &Path) -> client_core::config::DockerChannel {
    use client_core::config::DockerChannel;
    use client_core::constants::docker::{DOCKER_DIR_NAME, IMAGES_DIR_NAME};
    let offline_prefix = format!("{DOCKER_DIR_NAME}/{IMAGES_DIR_NAME}/");
    let has_offline_tar = std::fs::File::open(archive_path)
        .ok()
        .and_then(|file| zip::ZipArchive::new(file).ok())
        .is_some_and(|mut zip| {
            (0..zip.len()).any(|index| {
                zip.by_index(index).is_ok_and(|entry| {
                    !entry.is_dir()
                        && entry.name().starts_with(&offline_prefix)
                        && entry.name().ends_with(".tar")
                })
            })
        });
    if has_offline_tar {
        DockerChannel::Images
    } else {
        DockerChannel::Registry
    }
}

/// 执行自动升级部署流程（离线全量通道：包内自带 docker/images/*.tar）
pub async fn run_auto_upgrade_deploy(
    app: &mut CliApp,
    frontend_port: Option<u16>,
    config_file: Option<PathBuf>,
    project_name: Option<String>,
    force_full: bool,
) -> Result<()> {
    run_channel_deployment(
        app,
        frontend_port,
        config_file,
        project_name,
        client_core::config::DockerChannel::Images,
        force_full,
    )
    .await
}

/// 执行瘦通道部署：清单取自 registry.json，包内没有离线镜像 tar，
/// 镜像在**停服之前**按候选包 Compose 的引用从仓库拉取。
pub async fn run_registry_deploy(
    app: &mut CliApp,
    frontend_port: Option<u16>,
    config_file: Option<PathBuf>,
    project_name: Option<String>,
    force_full: bool,
) -> Result<()> {
    run_channel_deployment(
        app,
        frontend_port,
        config_file,
        project_name,
        client_core::config::DockerChannel::Registry,
        force_full,
    )
    .await
}

/// 两条通道共用同一条部署时序：换文件、回滚、MySQL 边界这些危险部分只有一份实现，
/// 差异只有三处——读哪份清单、停服前是否先拉镜像、成功后把 `docker_channel` 记成什么。
async fn run_channel_deployment(
    app: &mut CliApp,
    frontend_port: Option<u16>,
    config_file: Option<PathBuf>,
    project_name: Option<String>,
    channel: client_core::config::DockerChannel,
    force_full: bool,
) -> Result<()> {
    info!("🚀 Starting auto-upgrade deployment...");

    // 如果指定了端口，显示端口信息
    if let Some(port) = frontend_port {
        info!("🔌 Custom frontend port: {port}", port = port);
    }

    // 如果指定了配置文件，显示配置文件信息
    if let Some(config_path) = &config_file {
        info!(
            "📄 Custom docker-compose configuration file: {path}",
            path = config_path.display()
        );
    }

    // 注意：CLI版本检查已经在 main.rs 中优先处理，这里不再重复检查
    info!("✅ CLI version pre-check complete, starting upgrade deployment");

    let context = DeploymentContext::new(&app.docker_manager, &config_file, &project_name)?;
    let docker_manager = &context.manager;

    // 1. 获取最新版本信息并下载
    info!("📥 Downloading the latest Docker service version...");

    // 下载策略只读取一次 manifest；替包时记录策略目标，无替包时保留当前部署版本。
    // 清单来源由命令决定，而不是由本机上次用哪条通道部署决定：同一台机器可以在两条
    // 通道之间切换，读错清单会拿到与本命令语义不符的包。
    // force_full 是"同版本跨通道换包/强制重下"的唯一入口：默认 false 时同版本仍判
    // NoUpgrade（行为不变），置位后策略层走 FullUpgrade 并按本命令的通道取清单。
    let upgrade_args = crate::cli::UpgradeArgs {
        force: force_full,
        check: false,
    };
    let upgrade_strategy = update::run_upgrade(app, upgrade_args, channel, false).await?;
    let target_version =
        deployment_target_version(&upgrade_strategy, &app.config.get_docker_versions());

    let had_existing_compose = docker_manager.get_compose_file().is_file();
    preflight_current_config(
        docker_manager.get_compose_file(),
        docker_manager.get_env_file(),
        &context.package_root,
    )?;
    // Initial installations also validate the candidate before extraction.
    preflight_candidate_package(
        app,
        &upgrade_strategy,
        docker_manager.get_env_file(),
        docker_manager.get_compose_file(),
    )
    .context("Candidate package preflight failed before stopping services")?;
    let package_path = docker_service::package_path_for_strategy(app, &upgrade_strategy)?;
    // Stage and probe affected managed directories before stopping services.
    // Neither the docker root nor any existing persistent tree is moved.
    let mut replacement = match package_path.as_deref() {
        Some(path) => {
            // 大包（full 通道 14GB 级）的解压+全量哈希是十分钟级的静默工作，
            // 不打日志会被当成卡死（2026-10-28 用户部署实测反馈）。
            info!(
                "📦 Staging candidate package (extracting archive, hashing managed \
                 files and probing directories; this can take several minutes for \
                 full-channel packages)..."
            );
            Some(
                crate::utils::package_replace::PackageReplacement::prepare_async(
                    path,
                    &upgrade_strategy,
                    &context.package_root,
                    docker_manager.get_env_file(),
                    true,
                )
                .await
                .context("Package replacement preflight failed before stopping services")?,
            )
        }
        None => None,
    };
    if channel == client_core::config::DockerChannel::Registry {
        // 6. 瘦通道：镜像必须在停服**之前**全部就绪。放在停服之后就把停机窗口拉长成
        //    "传镜像 + 起服务"，而且传输失败时服务已经全停了。
        if let Some(path) = package_path.as_deref() {
            pull_candidate_images_before_stop(docker_manager, path, docker_manager.get_env_file())
                .await?;
        }
    }
    // 通道必须在 `prepare_services` 读到它之前落定，两条通道对"镜像从哪来"的要求相反。
    let deployed_channel = channel_to_record(
        package_path.as_deref(),
        channel,
        app.config.get_docker_channel(),
    );
    if package_path.is_some() {
        record_deployment_channel(app, deployed_channel)?;
    } else {
        info!("ℹ️ Nothing new to deploy; the recorded image delivery channel is unchanged");
    }
    if had_existing_compose {
        // 3. 🛑 停止服务并等待（使用统一的公共方法）
        let stopped = docker_service::stop_docker_services_and_wait(
            app,
            config_file.clone(),
            project_name.clone(),
        )
        .await?;
        if !stopped {
            return Err(anyhow::anyhow!(
                "Timed out stopping old services; refusing to upgrade MySQL"
            ));
        }
    }

    // 5. 🔍 提前检查并创建挂载目录（重要：Windows Podman Desktop 需要）
    info!("🔍 Checking and creating mount directories...");
    // DockerManager 已在停服前创建并用于预检（见上方 F06 注释），此处直接复用

    // 使用新的环境检测机制
    let runtime_env = docker_manager.get_runtime_environment();

    if runtime_env.needs_special_handling() {
        info!("⚠️ Windows Podman Desktop detected, pre-creating mount directories");
        info!("Environment info: {env}", env = runtime_env.summary());
        info!("Podman Desktop does not auto-create mount directories; manual creation is required");

        if let Err(e) = docker_manager.ensure_host_volumes_exist().await {
            warn!(
                "⚠️ Mount directory check/creation failed: {error}",
                error = crate::format_error_with_env(&e, docker_manager.get_env_file())
            );
            warn!("Continuing execution, but container startup may fail");
        } else {
            info!("✅ Mount directory check complete");
        }
    } else {
        info!(
            "ℹ️ Current environment: {env} (no special handling needed)",
            env = runtime_env.summary()
        );
    }

    if let Some(replacement) = replacement.as_mut() {
        replacement.apply()?;
        if let Err(error) = fix_script_permissions().await {
            return replacement.recover_error(error);
        }
    }
    let mut staged = StagedDeployment {
        had_existing_compose,
        target_version: &target_version,
        channel: deployed_channel,
        database_starting: false,
        replacement: replacement.as_mut(),
    };
    let deployment = run_staged_deployment(
        app,
        frontend_port,
        config_file,
        project_name,
        &context,
        &mut staged,
    )
    .await;
    let database_starting = staged.database_starting;
    finish_package_deployment(replacement, deployment, database_starting)
}

/// 停服之前把候选包 Compose 引用的镜像全部拉到本地并按交付清单校验身份。
///
/// 幂等：交付凭据已命中的引用只做 inspect、不重新传输；没有凭据的引用（含浮动 `:latest`）
/// 每次都执行 pull，否则"取最新"就变成"复用上次拉的那份"。断点重跑不会重复下载上 GB 的
/// 镜像层 —— registry 内容没变时 Docker 自己只解析 manifest。失败一定发生在停服之前，
/// 服务照旧跑在旧版本上。
async fn pull_candidate_images_before_stop(
    docker_manager: &DockerManager,
    package_path: &Path,
    env_path: &Path,
) -> Result<()> {
    use crate::docker_service::registry_images::{
        PullPolicy, plan_from_candidate_package, pull_candidate_images,
    };
    // 清单里的 architecture 用的是 docker 的词汇（amd64/arm64），与交付清单预检走的
    // `get_system_architecture` 同一个入口；client_core::architecture 那套是
    // x86_64/aarch64，喂进来会每次都判成不匹配。
    let architecture = crate::docker_service::get_system_architecture();
    let plan = plan_from_candidate_package(package_path, env_path, architecture.as_str())
        .context("Cannot plan registry images from the candidate package")?;
    info!(
        "🧭 Registry deployment must ensure {} image(s) for {architecture} before stopping services",
        plan.len()
    );
    let started = std::time::Instant::now();
    let report = pull_candidate_images(
        docker_manager,
        &plan,
        &PullPolicy::default(),
        architecture.as_str(),
    )
    .await
    .context("Registry images were not ready; services were left running on the old version")?;
    let drift_note = if report.drifted.is_empty() {
        String::new()
    } else {
        format!(
            ", {} drifted beyond the receipt (deployed with the registry's current \
             image; see the ⚠️ warnings above)",
            report.drifted.len()
        )
    };
    info!(
        "✅ Images ready in {}s: {} pulled, {} already matched the delivery receipt{}",
        started.elapsed().as_secs(),
        report.pulled.len(),
        report.reused.len(),
        drift_note
    );
    Ok(())
}

/// Recover only managed release files before MySQL starts. From MySQL startup
/// (which includes initdb) onward, never restore database files or switch release
/// files underneath a running database automatically.
fn finish_package_deployment(
    mut replacement: Option<crate::utils::package_replace::PackageReplacement>,
    deployment: Result<()>,
    database_starting: bool,
) -> Result<()> {
    match deployment {
        Ok(()) => match replacement {
            Some(replacement) => replacement.finish(),
            None => Ok(()),
        },
        Err(error) => {
            if let Some(replacement) = replacement.as_mut() {
                if !database_starting {
                    return replacement.recover_error(error);
                }
                let recovery = replacement.retain_for_recovery();
                return Err(error.context(format!(
                    "Deployment failed after MySQL startup; managed package recovery files retained at {}; persistent data was not rolled back and deployment completion was not confirmed",
                    recovery.display(),
                )));
            }
            Err(error)
        }
    }
}

/// 预约延迟执行自动升级部署
#[allow(dead_code)]
/// 显示自动升级部署状态
pub async fn show_status(app: &mut CliApp) -> Result<()> {
    let config_manager =
        client_core::config_manager::ConfigManager::new_with_database(app.database.clone());

    info!("📊 Auto-upgrade deployment status:");
    info!("Feature status: implemented");
    let channel = app.config.get_docker_channel();
    // 两条通道对"镜像从哪来"的要求相反，所以这台机器当前是哪条必须看得见。
    info!(
        "Image delivery channel: {channel} ({hint})",
        channel = channel.as_str(),
        hint = if channel.loads_offline_images() {
            "offline package carries docker/images/*.tar"
        } else {
            "slim package, images pulled from the registry"
        }
    );
    info!("Process: download latest version -> smart backup -> deploy services -> start services");

    // 显示待执行的升级任务
    match config_manager.get_pending_upgrade_tasks().await {
        Ok(tasks) => {
            if tasks.is_empty() {
                info!("📋 Upgrade tasks: no pending upgrade tasks");
            } else {
                info!("📋 Pending upgrade tasks:");
                for task in tasks {
                    info!("- Task ID: {id}", id = task.task_id);
                    info!("Name: {name}", name = task.task_name);
                    info!("Type: {type_name}", type_name = task.upgrade_type);
                    info!("Status: {status}", status = task.status);
                    info!(
                        "Planned execution time: {time}",
                        time = task.schedule_time.format("%Y-%m-%d %H:%M:%S UTC")
                    );
                    if let Some(target_version) = &task.target_version {
                        info!("Target version: {version}", version = target_version);
                    }
                    if let Some(progress) = task.progress {
                        info!("Progress: {progress}%", progress = progress);
                    }
                    if let Some(error) = &task.error_message {
                        warn!("Error message: {error}", error = error);
                    }
                }
            }
        }
        Err(e) => {
            warn!(
                "⚠️ Failed to obtain upgrade task information: {error}",
                error = e.to_string()
            );
            info!("Note: Task query capability is limited in this version");
        }
    }

    // 显示当前Docker服务状态
    info!("🐳 Current Docker service status:");
    docker_service::check_docker_services_status(app).await?;

    // 显示最近的备份
    info!("📝 Recent backups:");
    backup::run_list_backups(app).await?;

    Ok(())
}

/// 归档差异SQL文件
///
/// # 参数
/// - `diff_sql_path`: 差异SQL文件路径
/// - `status`: 状态标识 ("executed", "failed", "no_exec")
async fn archive_diff_sql_file(diff_sql_path: &Path, status: &str) -> Result<Option<PathBuf>> {
    if !diff_sql_path.is_file() {
        return Ok(None);
    }

    let parent = diff_sql_path.parent().unwrap_or(Path::new("."));
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%f");
    let new_name = format!("diff_sql_{}_{}.sql", status, timestamp);
    let new_path = parent.join(new_name);

    match fs::rename(diff_sql_path, &new_path) {
        Ok(_) => {
            let status_desc = match status {
                "executed" => t!("auto_upgrade_deploy.diff_sql_executed"),
                "failed" => t!("auto_upgrade_deploy.diff_sql_failed"),
                "no_exec" => t!("auto_upgrade_deploy.diff_sql_no_exec"),
                _ => t!("auto_upgrade_deploy.diff_sql_archived"),
            };
            info!(
                "📝 {status} diff SQL file: {path}",
                status = status_desc,
                path = new_path.display()
            );
            Ok(Some(new_path))
        }
        Err(e) => {
            warn!(
                "⚠️ Failed to archive diff SQL file: {error}",
                error = e.to_string()
            );
            Ok(None) // 归档失败不影响主流程
        }
    }
}

type DatabaseTemplateTables =
    std::collections::HashMap<String, client_core::sql_diff::TableDefinition>;

fn local_report_timestamp() -> String {
    chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S%.3f %z")
        .to_string()
}

#[derive(serde::Serialize)]
struct MigrationDbReport {
    database: String,
    template_tables: usize,
    template_columns: usize,
    changes: String,
    added_tables: Vec<String>,
}

#[derive(serde::Serialize, Default)]
struct SchemaVerificationReport {
    passed: bool,
    checked_tables: usize,
    checked_columns: usize,
    missing_tables: Vec<String>,
    missing_columns: Vec<String>,
}

impl SchemaVerificationReport {
    fn failure_message(&self) -> String {
        let format_items = |items: &[String]| {
            let mut sorted = items.to_vec();
            sorted.sort();
            const LIMIT: usize = 20;
            if sorted.len() > LIMIT {
                let remaining = sorted.len() - LIMIT;
                format!("{} ... (+{} more)", sorted[..LIMIT].join(", "), remaining)
            } else {
                sorted.join(", ")
            }
        };
        format!(
            "Post-migration schema verification failed: {} missing table(s), {} missing column(s); tables=[{}] columns=[{}]; see {}/{}",
            self.missing_tables.len(),
            self.missing_columns.len(),
            format_items(&self.missing_tables),
            format_items(&self.missing_columns),
            sql::TEMP_SQL_DIR,
            sql::MIGRATION_REPORT_FILE
        )
    }
}

#[derive(serde::Serialize)]
struct MigrationReport {
    schema_version: u32,
    status: String,
    stage: String,
    started_at: String,
    updated_at: String,
    finished_at: Option<String>,
    package_root: String,
    schema_source: String,
    manual_sql_files: Vec<String>,
    diff_file: Option<String>,
    sql_statements: usize,
    error: Option<String>,
    databases: Vec<MigrationDbReport>,
    verification: Option<SchemaVerificationReport>,
}

impl MigrationReport {
    fn new(package_root: &Path, manual_sql_files: &[PathBuf]) -> Self {
        let now = local_report_timestamp();
        Self {
            schema_version: 1,
            status: "running".to_string(),
            stage: "preparing".to_string(),
            started_at: now.clone(),
            updated_at: now,
            finished_at: None,
            package_root: package_root.display().to_string(),
            schema_source: if manual_sql_files.is_empty() {
                "installed_package".to_string()
            } else {
                "manual_sql_files".to_string()
            },
            manual_sql_files: manual_sql_files
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            diff_file: None,
            sql_statements: 0,
            error: None,
            databases: Vec::new(),
            verification: None,
        }
    }

    fn path(temp_sql_dir: &Path) -> PathBuf {
        temp_sql_dir.join(sql::MIGRATION_REPORT_FILE)
    }

    fn write(&self, temp_sql_dir: &Path) {
        let path = Self::path(temp_sql_dir);
        let body = match serde_json::to_vec_pretty(self) {
            Ok(body) => body,
            Err(error) => {
                warn!(
                    path = %path.display(),
                    error = %error,
                    "Failed to serialize database migration report"
                );
                return;
            }
        };
        let temporary = temp_sql_dir.join(format!(".{}.tmp", sql::MIGRATION_REPORT_FILE));
        if let Err(error) = fs::write(&temporary, body).and_then(|_| fs::rename(&temporary, &path))
        {
            warn!(
                path = %path.display(),
                error = %error,
                "Failed to write database migration report"
            );
        }
    }

    fn mark(&mut self, temp_sql_dir: &Path, stage: &str) {
        self.stage = stage.to_string();
        self.updated_at = local_report_timestamp();
        self.write(temp_sql_dir);
    }

    fn finish(&mut self, temp_sql_dir: &Path, status: &str, error: Option<String>) {
        let now = local_report_timestamp();
        self.status = status.to_string();
        self.updated_at = now.clone();
        self.finished_at = Some(now);
        self.error = error;
        self.write(temp_sql_dir);
    }
}

fn added_table_names_from_diff(diff_sql: &str) -> Vec<String> {
    diff_sql
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("-- Added table:")
                .map(|name| name.trim().to_string())
        })
        .filter(|name| !name.is_empty())
        .collect()
}

fn render_no_diff_note(description: &str, databases: &[String]) -> String {
    format!(
        "-- No executable database schema differences detected.\n-- Generated at: {}\n-- Databases checked: {}\n-- Details: {}\n-- The live schema already matches the target schema templates; no DDL was executed.\n",
        local_report_timestamp(),
        databases.join(", "),
        description
    )
}

fn read_target_template_tables(
    temp_sql_dir: &Path,
    database: &str,
) -> Result<DatabaseTemplateTables> {
    let path = temp_sql_dir.join(format!("{database}_new.sql"));
    let sql = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read target schema template {}", path.display()))?;
    let template = parse_schema_template(&sql)
        .with_context(|| format!("Failed to parse target schema template {}", path.display()))?;
    Ok(template.tables)
}

async fn verify_schema_matches_templates(
    executor: &MySqlExecutor,
    templates: &[(String, DatabaseTemplateTables)],
) -> Result<SchemaVerificationReport> {
    let mut report = SchemaVerificationReport::default();
    for (database, tables) in templates {
        let live = executor
            .fetch_live_table_columns(database)
            .await
            .with_context(|| {
                format!(
                    "Post-migration verification could not read live schema for database `{database}`"
                )
            })?;
        let mut table_names: Vec<&String> = tables.keys().collect();
        table_names.sort();
        for table_name in table_names {
            let table = &tables[table_name];
            match live.get(table_name) {
                None => report
                    .missing_tables
                    .push(format!("{database}.{table_name}")),
                Some(columns) => {
                    report.checked_tables += 1;
                    let mut column_names: Vec<&client_core::sql_diff::TableColumn> =
                        table.columns.iter().collect();
                    column_names.sort_by(|a, b| a.name.cmp(&b.name));
                    for column in column_names {
                        report.checked_columns += 1;
                        if !columns.contains(&column.name) {
                            report
                                .missing_columns
                                .push(format!("{database}.{table_name}.{}", column.name));
                        }
                    }
                }
            }
        }
    }
    report.passed = report.missing_tables.is_empty() && report.missing_columns.is_empty();
    Ok(report)
}

async fn verify_and_archive_without_execution(
    executor: &MySqlExecutor,
    diff_sql_path: &Path,
    temp_sql_dir: &Path,
    report: &mut MigrationReport,
    templates_for_verify: &[(String, DatabaseTemplateTables)],
) -> Result<()> {
    report.mark(temp_sql_dir, "verifying_schema");
    let verification = match verify_schema_matches_templates(executor, templates_for_verify).await {
        Ok(verification) => verification,
        Err(error) => {
            if let Ok(Some(path)) = archive_diff_sql_file(diff_sql_path, "failed").await {
                report.diff_file = Some(path.display().to_string());
            }
            return Err(error);
        }
    };
    let checked_tables = verification.checked_tables;
    let checked_columns = verification.checked_columns;
    let failure_message = if verification.passed {
        None
    } else {
        Some(verification.failure_message())
    };
    report.verification = Some(verification);
    if let Some(message) = failure_message {
        if let Ok(Some(path)) = archive_diff_sql_file(diff_sql_path, "failed").await {
            report.diff_file = Some(path.display().to_string());
        }
        report.mark(temp_sql_dir, "verification_failed");
        return Err(anyhow::anyhow!(message));
    }
    info!(
        checked_tables,
        checked_columns, "✅ Post-migration schema verification passed (no executable diff)"
    );
    if let Some(path) = archive_diff_sql_file(diff_sql_path, "no_exec").await? {
        report.diff_file = Some(path.display().to_string());
    }
    report.mark(temp_sql_dir, "verified_no_changes");
    report.finish(temp_sql_dir, "succeeded", None);
    Ok(())
}

/// legacy 迁移路径（包内无 mysql-schema-manifest.json 的旧包）：
/// 固定清单逐模板解析（建库/授权原句随模板 preamble 透传）→ 逐库 Live Diff。
async fn legacy_live_diff(
    temp_sql_dir: &Path,
    executor: &MySqlExecutor,
    package_root: &Path,
) -> Result<client_core::sql_diff::MultiDbDiffResult> {
    let compose = fs::read_to_string(package_root.join("docker-compose.yml"))
        .context("Failed to read legacy Compose for schema selection")?;
    let paths = crate::utils::legacy_schema::schema_paths(Some(&compose), |path| {
        package_root.join(path).exists()
    })?;
    let templates = crate::utils::legacy_schema::parse_templates(&paths, |path| {
        fs::read_to_string(package_root.join(path)).map_err(Into::into)
    })?;
    for (template_path, template) in paths.iter().zip(&templates) {
        let source_path = package_root.join(template_path);
        let new_sql_path = temp_sql_dir.join(format!("{}_new.sql", template.database));
        if new_sql_path.exists() {
            fs::remove_file(&new_sql_path)?;
        }
        fs::copy(&source_path, &new_sql_path).context(t!(
            "auto_upgrade_deploy.copy_sql_failed",
            src = source_path.display(),
            dst = new_sql_path.display()
        ))?;
        info!(database = %template.database, tables = template.tables.len(),
            path = %new_sql_path.display(), "📄 Copied schema template for database");
    }

    info!("📊 Generating SQL differences based on online schema (legacy fixed list)...");
    let diff_result = generate_live_schema_diff_multi(executor, &templates, "target version")
        .await
        .context(t!("auto_upgrade_deploy.generate_live_diff_failed"))?;

    Ok(diff_result)
}

async fn execute_sql_diff_upgrade(
    executor: &MySqlExecutor,
    package_root: &Path,
    manual_sql_files: &[PathBuf],
) -> Result<()> {
    let temp_sql_dir = Path::new(sql::TEMP_SQL_DIR);
    let diff_sql_path = temp_sql_dir.join(sql::DIFF_SQL_FILE);

    // 如果 temp_sql 目录已存在，先归档到 history_sql
    if temp_sql_dir.exists() {
        let history_dir = Path::new("history_sql");
        if !history_dir.exists() {
            fs::create_dir_all(history_dir)?;
            info!(
                "📁 Creating history SQL directory: {path}",
                path = history_dir.display()
            );
        }

        // 生成带时间戳的目录名
        let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let archive_name = format!("temp_sql_{}", timestamp);
        let archive_path = history_dir.join(&archive_name);

        // 移动 temp_sql 目录到 history_sql（带降级处理）
        match fs::rename(temp_sql_dir, &archive_path) {
            Ok(_) => {
                info!(
                    "📦 Archived old temp_sql directory to: {path}",
                    path = archive_path.display()
                );
            }
            Err(e) => {
                warn!(
                    "⚠️ Failed to archive temp_sql directory: {error}, try to clean it directly",
                    error = e.to_string()
                );
                // 降级：直接删除旧目录
                if let Err(e2) = fs::remove_dir_all(temp_sql_dir) {
                    warn!(
                        "⚠️ Failed to clean temp_sql directory: {error}, continue execution",
                        error = e2.to_string()
                    );
                } else {
                    info!("✅ The old temp_sql directory has been cleaned");
                }
            }
        }
    }

    // 创建临时SQL目录
    fs::create_dir_all(temp_sql_dir)?;
    let report_path = MigrationReport::path(temp_sql_dir);
    let workdir = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    info!(
        package_root = %package_root.display(),
        workdir = %workdir,
        report = %report_path.display(),
        "📁 Creating temp SQL directory and starting database migration"
    );
    let mut report = MigrationReport::new(package_root, manual_sql_files);
    report.write(temp_sql_dir);

    match execute_sql_diff_upgrade_inner(
        executor,
        package_root,
        manual_sql_files,
        temp_sql_dir,
        &diff_sql_path,
        &mut report,
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(error) => {
            let detail = format!("{error:#}");
            report.finish(temp_sql_dir, "failed", Some(detail.clone()));
            error!(
                stage = %report.stage,
                report = %report_path.display(),
                error = %detail,
                "❌ Database schema migration failed; diagnostic report saved"
            );
            Err(error)
        }
    }
}

async fn execute_sql_diff_upgrade_inner(
    executor: &MySqlExecutor,
    package_root: &Path,
    manual_sql_files: &[PathBuf],
    temp_sql_dir: &Path,
    diff_sql_path: &Path,
    report: &mut MigrationReport,
) -> Result<()> {
    let diff_result = if !manual_sql_files.is_empty() {
        report.mark(temp_sql_dir, "loading_manual_schema_files");
        let parsed_files = parse_manual_schema_files(manual_sql_files)?;
        let mut templates = Vec::with_capacity(parsed_files.len());
        for (source_path, sql, template) in parsed_files {
            let new_sql_path = temp_sql_dir.join(format!("{}_new.sql", template.database));
            fs::write(&new_sql_path, &sql).with_context(|| {
                format!(
                    "Failed to copy manual schema SQL file {} to {}",
                    source_path.display(),
                    new_sql_path.display()
                )
            })?;
            info!(
                database = %template.database,
                source = %source_path.display(),
                target = %new_sql_path.display(),
                tables = template.tables.len(),
                "📄 Using manual schema SQL file as target template"
            );
            let has_create_database = template
                .preamble_stmts
                .iter()
                .any(|statement| statement.to_ascii_uppercase().contains("CREATE DATABASE"));
            if !has_create_database
                && !executor
                    .schema_exists(&template.database)
                    .await
                    .with_context(|| {
                        format!(
                            "Failed to check whether database `{}` exists",
                            template.database
                        )
                    })?
            {
                anyhow::bail!(
                    "Target database `{}` does not exist; create it first or include a CREATE DATABASE statement in {}",
                    template.database,
                    source_path.display()
                );
            }
            templates.push(template);
        }
        report.mark(temp_sql_dir, "running_manual_live_diff");
        info!("📊 Manual migration: per-database Live Diff using specified SQL file(s)...");
        generate_live_schema_diff_multi(executor, &templates, "manual SQL file(s)")
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?
    } else {
        // 迁移计划：manifest v1（bootstrap → 授权 → 逐库 Live Diff）或 legacy 固定清单
        report.mark(temp_sql_dir, "resolving_migration_plan");
        let migration_plan = resolve_migration_plan(package_root)?;
        match &migration_plan {
            MigrationPlan::Manifest(manifest) => {
                report.mark(temp_sql_dir, "copying_schema_templates");
                // manifest 路径：留档各库模板副本；bootstrap/授权独立于表差异执行
                for schema in &manifest.schemas {
                    let source_path = package_root.join(&schema.path);
                    let new_sql_path = temp_sql_dir.join(format!("{}_new.sql", schema.database));
                    if new_sql_path.exists() {
                        fs::remove_file(&new_sql_path)?;
                    }
                    fs::copy(&source_path, &new_sql_path).context(t!(
                        "auto_upgrade_deploy.copy_sql_failed",
                        src = source_path.display(),
                        dst = new_sql_path.display()
                    ))?;
                    info!(
                        database = %schema.database,
                        path = %new_sql_path.display(),
                        "📄 Copied schema template for database"
                    );
                }
                info!("📊 Manifest migration: bootstrap → permissions → per-database Live Diff...");
                report.mark(temp_sql_dir, "running_manifest_migration");
                let app_user = executor.app_user().unwrap_or_default();
                client_core::mysql_manifest::run_manifest_migration(
                    executor,
                    manifest,
                    package_root,
                    app_user,
                )
                .await
                .context(t!("auto_upgrade_deploy.generate_live_diff_failed"))?
            }
            MigrationPlan::Legacy => {
                info!("📊 Legacy migration: fixed schema list → per-database Live Diff...");
                report.mark(temp_sql_dir, "running_legacy_live_diff");
                legacy_live_diff(temp_sql_dir, executor, package_root).await?
            }
        }
    };

    report.mark(temp_sql_dir, "parsing_target_templates");
    let mut templates_for_verify = Vec::with_capacity(diff_result.sections.len());
    let mut database_reports = Vec::with_capacity(diff_result.sections.len());
    for section in &diff_result.sections {
        let tables = read_target_template_tables(temp_sql_dir, &section.database)?;
        let template_tables = tables.len();
        let template_columns = tables.values().map(|table| table.columns.len()).sum();
        let added_tables = added_table_names_from_diff(&section.diff_sql);
        let changes = section.stats.summary();
        info!(
            database = %section.database,
            template_tables,
            template_columns,
            changes = %changes,
            added_tables = ?added_tables,
            "📊 Database schema diff summary"
        );
        database_reports.push(MigrationDbReport {
            database: section.database.clone(),
            template_tables,
            template_columns,
            changes,
            added_tables,
        });
        templates_for_verify.push((section.database.clone(), tables));
    }
    report.databases = database_reports;
    report.mark(temp_sql_dir, "live_diff_generated");
    info!(
        description = %diff_result.description,
        has_executable_sql = diff_result.has_executable_sql,
        has_warnings = diff_result.has_warnings,
        "📋 Difference generation completed"
    );

    // 逐库保存在线架构快照（SHOW CREATE TABLE 原文）
    for section in &diff_result.sections {
        let old_sql_path = temp_sql_dir.join(format!("{}_old.sql", section.database));
        fs::write(&old_sql_path, &section.live_sql)?;
        info!(
            database = %section.database,
            path = %old_sql_path.display(),
            "📄 Saved online schema SQL file"
        );
    }

    // 保存差异SQL文件（无论是否有可执行SQL，都保存以便查看）。
    // 无差异时也写入说明注释，避免留下一份 0 字节的 no_exec 文件让人误以为生成失败。
    let database_names: Vec<String> = diff_result
        .sections
        .iter()
        .map(|section| section.database.clone())
        .collect();
    let diff_content = if diff_result.diff_sql.trim().is_empty() {
        render_no_diff_note(&diff_result.description, &database_names)
    } else {
        diff_result.diff_sql.clone()
    };
    fs::write(diff_sql_path, &diff_content)
        .context(t!("auto_upgrade_deploy.save_diff_sql_failed"))?;
    report.mark(temp_sql_dir, "diff_written");
    info!(
        path = %diff_sql_path.display(),
        bytes = diff_content.len(),
        "📄 Diff SQL file saved"
    );

    // 判断差异类型并输出相应提示
    if !diff_result.has_executable_sql {
        // 没有可执行SQL（可能有警告，也可能完全无差异）
        if diff_result.has_warnings {
            // 只有人工处理提示，没有可执行的新增/修改 SQL。
            info!("⚠️ Schema difference detected: only manual changes (skipped)");
            info!("💡 Manual changes are listed in the diff file");
        } else {
            // 情况2：完全没有差异（既没有可执行SQL，也没有警告）
            info!(
                databases = ?database_names,
                "📄 No database schema differences; applied schema already matches target templates"
            );
        }

        verify_and_archive_without_execution(
            executor,
            diff_sql_path,
            temp_sql_dir,
            report,
            &templates_for_verify,
        )
        .await?;
        return Ok(());
    }

    // 情况3：有可执行的SQL语句（可能同时包含警告）
    // 再次确认是否真的有可执行的SQL语句（排除全是注释的情况）
    let executable_lines: Vec<&str> = diff_result
        .diff_sql
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with("--") && !trimmed.starts_with("/*")
        })
        .collect();

    if executable_lines.is_empty() {
        // 虽然 has_executable_sql 为 true，但实际没有可执行的SQL（可能是逻辑错误）
        warn!("⚠️ Difference detected but no executable SQL statements");
        verify_and_archive_without_execution(
            executor,
            diff_sql_path,
            temp_sql_dir,
            report,
            &templates_for_verify,
        )
        .await?;
        return Ok(());
    }

    info!(
        sql_lines = executable_lines.len(),
        has_warnings = diff_result.has_warnings,
        "🔄 Start database upgrade"
    );

    // 如果同时包含警告，提示用户注意（这是混合场景：既有新增/修改，又有删除）
    if diff_result.has_warnings {
        warn!("⚠️ Note: diff contains executable SQL and manual-change warnings");
        warn!("✓ Add/modify operations will execute normally");
        warn!("✗ Manual changes were skipped and must be reviewed separately");
        warn!("📄 See details: {path}", path = diff_sql_path.display());
    }

    report.mark(temp_sql_dir, "executing_diff_sql");
    info!("🚀 Starting one-pass diff SQL execution");
    match executor.execute_diff_sql_once(&diff_result.diff_sql).await {
        Ok(results) => {
            report.sql_statements = results.len();
            report.mark(temp_sql_dir, "diff_executed");
            info!(
                executed_statements = results.len(),
                "✅ Diff SQL statements executed successfully"
            );
            for result in results {
                info!("  {}", result);
            }

            report.mark(temp_sql_dir, "verifying_schema");
            let verification =
                match verify_schema_matches_templates(executor, &templates_for_verify).await {
                    Ok(verification) => verification,
                    Err(error) => {
                        if let Ok(Some(path)) = archive_diff_sql_file(diff_sql_path, "failed").await
                        {
                            report.diff_file = Some(path.display().to_string());
                        }
                        return Err(error);
                    }
                };
            let checked_tables = verification.checked_tables;
            let checked_columns = verification.checked_columns;
            let failure_message = if verification.passed {
                None
            } else {
                Some(verification.failure_message())
            };
            report.verification = Some(verification);
            if let Some(message) = failure_message {
                if let Ok(Some(path)) = archive_diff_sql_file(diff_sql_path, "failed").await {
                    report.diff_file = Some(path.display().to_string());
                }
                report.mark(temp_sql_dir, "verification_failed");
                return Err(anyhow::anyhow!(message));
            }
            info!(
                checked_tables,
                checked_columns,
                "✅ Post-migration schema verification passed; target tables and columns exist"
            );

            // 归档已执行的差异SQL文件
            if let Some(path) = archive_diff_sql_file(diff_sql_path, "executed").await? {
                report.diff_file = Some(path.display().to_string());
            }
            report.mark(temp_sql_dir, "verified");
            report.finish(temp_sql_dir, "succeeded", None);
        }
        Err(e) => {
            error!(error = %e, "❌ Database upgrade failed; inspect the failed diff SQL file and migration report");
            // 归档执行失败的差异SQL文件
            if let Ok(Some(path)) = archive_diff_sql_file(diff_sql_path, "failed").await {
                report.diff_file = Some(path.display().to_string());
            }
            return Err(e);
        }
    }

    Ok(())
}

/// 自动修复关键脚本文件权限
async fn fix_script_permissions() -> Result<()> {
    info!("🔧 Fixing critical script file permissions...");

    // 需要修复权限的脚本文件列表
    let script_files = ["docker/config/docker-entrypoint.sh"];

    #[cfg(unix)]
    let mut fixed_count = 0;
    #[cfg(not(unix))]
    let fixed_count = 0;
    let mut total_count = 0;

    for script_path in script_files.iter() {
        let path = std::path::Path::new(script_path);

        if path.exists() {
            total_count += 1;

            // 检查当前权限
            match std::fs::metadata(path) {
                Ok(metadata) => {
                    #[cfg(not(unix))]
                    let _ = metadata;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let current_mode = metadata.permissions().mode() & 0o777;

                        // 如果没有执行权限，添加执行权限
                        if current_mode & 0o111 == 0 {
                            info!(
                                "🔒 Fixed permissions: {path} (current: {current} -> target: 755)",
                                path = path.display(),
                                current = format!("{:o}", current_mode)
                            );

                            let new_permissions = std::fs::Permissions::from_mode(0o755);
                            if let Err(e) = std::fs::set_permissions(path, new_permissions) {
                                warn!(
                                    "⚠️ Failed to fix permission {path}: {error}",
                                    path = path.display(),
                                    error = e.to_string()
                                );
                            } else {
                                fixed_count += 1;
                                info!("✅ Permission fixed: {path}", path = path.display());
                            }
                        } else {
                            info!(
                                "✓ Permission is correct: {path} ({mode})",
                                path = path.display(),
                                mode = format!("{:o}", current_mode)
                            );
                        }
                    }

                    #[cfg(not(unix))]
                    {
                        info!(
                            "ℹ️ Non-Unix systems, skip permission fix: {path}",
                            path = path.display()
                        );
                    }
                }
                Err(e) => {
                    warn!(
                        "⚠️ Unable to read file metadata {path}: {error}",
                        path = path.display(),
                        error = e.to_string()
                    );
                }
            }
        } else {
            info!(
                "📄 The script file does not exist, skip: {path}",
                path = script_path
            );
        }
    }

    if total_count > 0 {
        info!(
            "🔧 Permission fix complete: {fixed}/{total} scripts fixed",
            fixed = fixed_count,
            total = total_count
        );
    } else {
        info!("📄 No script files found that require permission fixes");
    }

    Ok(())
}

/// 检查并安装 nuwax-cli 更新（独立函数，用于早期检查）
/// 这个函数可以在数据库初始化之前调用，避免数据库锁冲突
pub async fn check_and_install_nuwax_cli_update_early() -> Result<()> {
    use crate::commands::check_update::{check_for_updates, install_release};

    info!("🔍 Prioritizing nuwax-cli version check (before database initialization)...");

    // 检查更新
    let version_info = match check_for_updates().await {
        Ok(info) => {
            info!(
                "✅ Version check completed: current={current}, latest={latest}",
                current = info.current_version,
                latest = info.latest_version
            );
            info
        }
        Err(e) => {
            error!(
                "❌ Failed to check for updates: {error}",
                error = e.to_string()
            );
            return Err(e);
        }
    };

    // 如果有更新，进行安装
    if version_info.is_update_available {
        info!(
            "🚀 Found new version of nuwax-cli: {current} -> {latest}",
            current = version_info.current_version,
            latest = version_info.latest_version
        );
        info!("📥 Starting automatic update installation...");

        match install_release(
            &version_info.download_url.unwrap_or_default(),
            &version_info.latest_version,
        )
        .await
        {
            Ok(_) => {
                // 当前进程仍是旧版本代码，无法就地继续，只能退出后由用户重新执行命令。
                // 「请重新运行」的提示只属于升级流程：通用的 install_release 不打印它，
                // 以免单独执行 `check-update install` 时误导用户去触发一次平台升级。
                info!("✅ nuwax-cli updated successfully!");
                info!("{}", t!("check_update.rerun_command_hint"));
                std::process::exit(0);
            }
            Err(e) => {
                error!(
                    "❌ nuwax-cli automatic update failed: {error}",
                    error = e.to_string()
                );
                error!(
                    "Please check the network connection or run manually: nuwax-cli check-update install"
                );
                return Err(e);
            }
        }
    } else {
        info!("✅ nuwax-cli is already up to date");
    }

    Ok(())
}

/// 离线部署入口函数
pub async fn run_offline_deploy(
    app: &mut CliApp,
    archive_path: PathBuf,
    version: String,
    frontend_port: Option<u16>,
    config_file: Option<PathBuf>,
    project_name: Option<String>,
) -> Result<()> {
    info!(
        "📦 Starting offline deployment from: {path}",
        path = archive_path.display()
    );

    let context = DeploymentContext::new(&app.docker_manager, &config_file, &project_name)?;
    let docker_manager = &context.manager;
    validate_offline_env_aliases(docker_manager.get_env_file(), &context.package_root)?;

    // 1. 验证文件存在
    if !archive_path.exists() {
        return Err(anyhow::anyhow!(
            "Archive file not found: {}. Please check the file path.",
            archive_path.display()
        ));
    }

    crate::utils::validate_archive_paths(&archive_path)
        .context("Archive package validation failed")?;
    validate_offline_archive_sql(&archive_path)
        .context("Offline package MySQL DDL preflight failed")?;

    // 2. 解析版本号
    let version: client_core::version::Version =
        version.parse().context("Invalid version format")?;

    info!(
        "   Target version: {version}",
        version = version.to_string()
    );

    let had_existing_compose = docker_manager.get_compose_file().is_file();
    preflight_current_config(
        docker_manager.get_compose_file(),
        docker_manager.get_env_file(),
        &context.package_root,
    )?;
    preflight_candidate_package_at(&archive_path, false, docker_manager.get_env_file())
        .context("Offline package preflight failed before stopping services")?;
    // 通道必须在 `prepare_services` 读到它之前落定（与 run_channel_deployment 同一纪律）：
    // offline 部署可能带上任一通道的包，而 prepare_services 按配置的旧记账决定
    // "加载包内 tar"还是"compose pull"——胖包机器离线部署瘦包时，旧记账 images 会让
    // 本次部署去找并不存在的 tar（2026-10-26 逻辑复查补上；成功后 update_config_version
    // 幂等重写同一值）。
    record_deployment_channel(app, offline_package_channel(&archive_path))?;
    let upgrade_strategy = UpgradeStrategy::FullUpgrade {
        url: String::new(),
        hash: String::new(),
        signature: String::new(),
        target_version: version.clone(),
        download_type: client_core::upgrade_strategy::DownloadType::Full,
    };
    info!(
        "📦 Staging candidate package (extracting archive, hashing managed files and \
         probing directories; this can take several minutes for full-channel packages)..."
    );
    let mut replacement = crate::utils::package_replace::PackageReplacement::prepare_async(
        &archive_path,
        &upgrade_strategy,
        &context.package_root,
        docker_manager.get_env_file(),
        true,
    )
    .await
    .context("Offline package replacement preflight failed before stopping services")?;
    if had_existing_compose {
        // 停止服务并等待
        let stopped = docker_service::stop_docker_services_and_wait(
            app,
            config_file.clone(),
            project_name.clone(),
        )
        .await?;
        if !stopped {
            return Err(anyhow::anyhow!(
                "Timed out stopping old services; refusing to upgrade MySQL"
            ));
        }
    }

    // 4. DockerManager 已在停服前创建（用于预检），此处直接复用

    // 5. 环境检测（Podman Desktop 需要预先创建挂载目录）
    let runtime_env = docker_manager.get_runtime_environment();
    if runtime_env.needs_special_handling() {
        info!("⚠️ Windows Podman Desktop detected, pre-creating mount directories");
        if let Err(e) = docker_manager.ensure_host_volumes_exist().await {
            warn!(
                "⚠️ Mount directory check/creation failed: {error}",
                error = crate::format_error_with_env(&e, docker_manager.get_env_file())
            );
        }
    }

    replacement.apply()?;
    if let Err(error) = fix_script_permissions().await {
        return replacement.recover_error(error);
    }
    let target_version = version.to_string();
    let mut staged = StagedDeployment {
        had_existing_compose,
        target_version: &target_version,
        // 记账跟包走：瘦包过 offline-deploy 也必须记 registry，否则下次 run 选错清单。
        channel: offline_package_channel(&archive_path),
        database_starting: false,
        replacement: Some(&mut replacement),
    };
    let deployment = run_staged_deployment(
        app,
        frontend_port,
        config_file,
        project_name,
        &context,
        &mut staged,
    )
    .await;
    let database_starting = staged.database_starting;
    finish_package_deployment(Some(replacement), deployment, database_starting)
}

#[cfg(test)]
mod tests {
    use super::{
        MigrationReport, OnlineEnvPreserve, SchemaVerificationReport, UpgradeStrategy,
        added_table_names_from_diff, offline_package_channel, parse_manual_schema_files,
        render_no_diff_note, validate_offline_archive_sql,
    };
    use anyhow::{Context, Result};
    use client_core::config::DockerChannel;
    use flate2::{Compression, write::GzEncoder};
    use std::{fs::File, io::Write, path::Path, sync::Arc};

    /// 记账跟包走（2026-10-26 beta slim 0.0.136 实测教训）：带离线 tar 的包记 images，
    /// 瘦包记 registry——否则瘦包过 offline-deploy 后，下次 run 选 full 清单并按
    /// tar 加载，报 `No image files found`。
    #[test]
    fn offline_channel_follows_the_package_contents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let write_zip = |name: &str, entries: &[&str]| -> Result<std::path::PathBuf> {
            let path = temp.path().join(name);
            let mut zip = zip::ZipWriter::new(File::create(&path)?);
            for entry in entries {
                zip.start_file(*entry, zip::write::SimpleFileOptions::default())
                    .context("start zip entry")?;
                zip.write_all(b"x").context("write zip entry")?;
            }
            zip.finish().context("finish zip")?;
            Ok(path)
        };

        let fat = write_zip(
            "fat.zip",
            &["docker/docker-compose.yml", "docker/images/mysql.tar"],
        )?;
        assert_eq!(offline_package_channel(&fat), DockerChannel::Images);

        let slim = write_zip(
            "slim.zip",
            &["docker/docker-compose.yml", "docker/DELIVERY_MANIFEST.json"],
        )?;
        assert_eq!(offline_package_channel(&slim), DockerChannel::Registry);

        // 空目录条目不算离线镜像：只有目录占位、没有 tar 文件仍是瘦包。
        let empty_images = write_zip(
            "empty-images.zip",
            &["docker/images/", "docker/docker-compose.yml"],
        )?;
        assert_eq!(
            offline_package_channel(&empty_images),
            DockerChannel::Registry
        );
        Ok(())
    }

    fn valid_platform_sql() -> &'static str {
        "CREATE DATABASE IF NOT EXISTS agent_platform;\n\
         GRANT ALL PRIVILEGES ON agent_platform.* TO 'agent_platform'@'%';\n\
         USE agent_platform;\n\
         CREATE TABLE users (id INT);"
    }

    fn valid_im_sql() -> &'static str {
        "CREATE DATABASE IF NOT EXISTS `nuwax_im`;\n\
         USE `nuwax_im`;\n\
         CREATE TABLE im_users (id INT);"
    }

    fn write_archive(path: &Path, platform: Option<&str>, im: Option<&str>) -> Result<()> {
        let encoder = GzEncoder::new(File::create(path)?, Compression::default());
        let mut archive = tar::Builder::new(encoder);
        for (name, sql) in [
            ("docker/config/init_mysql.sql", platform),
            ("docker/config/init_mysql_im.sql", im),
        ] {
            if let Some(sql) = sql {
                let mut header = tar::Header::new_gnu();
                header.set_size(sql.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                archive.append_data(&mut header, name, sql.as_bytes())?;
            }
        }
        archive.finish()?;
        archive.into_inner()?.finish()?.flush()?;
        Ok(())
    }

    #[test]
    fn tar_patch_is_rejected_during_candidate_preflight() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("patch.tar.gz");
        write_archive(&archive, Some(valid_platform_sql()), Some(valid_im_sql()))?;
        let error =
            super::preflight_candidate_package_at(&archive, true, &directory.path().join(".env"))
                .err()
                .context("TAR.GZ incremental application must fail before extraction")?;
        assert!(error.to_string().contains("ZIP"));
        Ok(())
    }

    /// 部署成功后版本号与镜像交付通道必须一起落盘：只记版本会让下一次
    /// `prepare_services` 沿用上一条命令的通道，而两条通道对镜像来源的要求相反。
    #[test]
    fn deployment_records_the_channel_that_just_ran_alongside_the_version() -> Result<()> {
        use client_core::config::{AppConfig, DockerChannel};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("config.toml");
        for channel in [DockerChannel::Images, DockerChannel::Registry] {
            let mut config = Arc::new(AppConfig::default());
            config.save_to_file(&path)?;
            super::update_config_version(&mut config, &path, "0.0.120", channel)?;
            let restored = AppConfig::load_from_file(&path)?;
            assert_eq!(restored.get_docker_versions(), "0.0.120");
            assert_eq!(
                restored.get_docker_channel(),
                channel,
                "通道 {channel:?} 没有落盘"
            );
        }
        Ok(())
    }

    /// 无包可换时不能把配置里的通道翻成命令自带的那条：磁盘上的产物还是上一条命令的通道
    /// 装的，翻过去之后下一次部署会按错误的通道取镜像（瘦通道装完会删掉历史 tar）。
    #[test]
    fn a_deploy_without_a_package_keeps_the_recorded_channel() {
        use client_core::config::DockerChannel;

        let package = std::path::Path::new("/tmp/candidate.zip");
        for recorded in [DockerChannel::Images, DockerChannel::Registry] {
            let opposite = match recorded {
                DockerChannel::Images => DockerChannel::Registry,
                DockerChannel::Registry => DockerChannel::Images,
            };
            assert_eq!(
                super::channel_to_record(Some(package), opposite, recorded),
                opposite,
                "换了包就要按本次命令的通道记账"
            );
            assert_eq!(
                super::channel_to_record(None, opposite, recorded),
                recorded,
                "没换包时记录必须原样保留"
            );
        }
    }

    #[test]
    fn selected_env_defaults_and_restore_use_the_selected_file() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker = directory.path().join("docker");
        std::fs::create_dir_all(docker.join("secrets"))?;
        let selected = docker.join("secrets/operator.env");
        let default = docker.join(".env");
        std::fs::write(&selected, "EXISTING=operator\n")?;
        std::fs::write(&default, "EXISTING=default\n")?;
        let snapshot = OnlineEnvPreserve::capture(&selected)?;
        snapshot.merge_defaults("EXISTING=package\nNEW_KEY=added\n")?;
        assert_eq!(
            std::fs::read_to_string(&selected)?,
            "EXISTING=operator\nNEW_KEY=added\n"
        );
        assert_eq!(std::fs::read_to_string(&default)?, "EXISTING=default\n");
        snapshot.restore()?;
        assert_eq!(std::fs::read_to_string(&selected)?, "EXISTING=operator\n");
        assert_eq!(
            std::fs::read_dir(directory.path())?.count(),
            1,
            "no secrets backup is left on disk"
        );
        Ok(())
    }

    #[test]
    fn absent_selected_env_is_created_from_defaults() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let selected = directory.path().join("secrets/operator.env");
        let snapshot = OnlineEnvPreserve::capture(&selected)?;
        snapshot.merge_defaults("NEW_KEY=added\n")?;
        assert_eq!(std::fs::read_to_string(&selected)?, "NEW_KEY=added\n");
        Ok(())
    }

    #[test]
    fn context_rejects_custom_compose_before_package_changes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("docker");
        let env = directory.path().join("secrets/operator.env");
        super::DeploymentContext::validate_paths(&root.join("docker-compose.yml"), &env, &root)?;
        assert!(
            super::DeploymentContext::validate_paths(&root.join("custom.yml"), &env, &root)
                .is_err()
        );
        assert!(
            !root.exists(),
            "context validation must not mutate package files"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn offline_accepts_external_leaf_and_parent_aliases_into_preserved_package() -> Result<()> {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir()?;
        let package = directory.path().join("docker");
        std::fs::create_dir_all(package.join("secrets"))?;
        let target = package.join("secrets/operator.env");
        std::fs::write(&target, "OPERATOR=fixture\n")?;
        let leaf = directory.path().join("external.env");
        symlink(&target, &leaf)?;
        super::validate_offline_env_aliases(&leaf, &package)?;

        let parent = directory.path().join("external-secrets");
        symlink(package.join("secrets"), &parent)?;
        super::validate_offline_env_aliases(&parent.join("operator.env"), &package)?;
        assert_eq!(std::fs::read_to_string(&target)?, "OPERATOR=fixture\n");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn offline_accepts_plain_inner_env_and_aliases_with_stable_external_targets() -> Result<()> {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir()?;
        let package = directory.path().join("docker");
        std::fs::create_dir_all(package.join("secrets"))?;
        let inner = package.join("secrets/operator.env");
        std::fs::write(&inner, "OPERATOR=fixture\n")?;
        super::validate_offline_env_aliases(&inner, &package)?;

        let external = directory.path().join("stable.env");
        std::fs::write(&external, "OPERATOR=external-fixture\n")?;
        let alias = directory.path().join("external-alias.env");
        symlink(&external, &alias)?;
        super::validate_offline_env_aliases(&alias, &package)?;

        let inside_alias = package.join("inside-alias.env");
        symlink(&external, &inside_alias)?;
        super::validate_offline_env_aliases(&inside_alias, &package)?;

        // An alias above the package root is equivalent to macOS /var or /tmp:
        // its target is an ancestor of the root, not something moved with it.
        let system_parent = directory.path().join("system-parent-alias");
        symlink(directory.path(), &system_parent)?;
        super::validate_offline_env_aliases(
            &system_parent.join("docker/secrets/operator.env"),
            &system_parent.join("docker"),
        )?;
        Ok(())
    }

    #[test]
    fn no_upgrade_with_older_manifest_keeps_deployed_version() -> Result<()> {
        let strategy = UpgradeStrategy::NoUpgrade {
            target_version: "9.71.1.0".parse()?,
        };
        assert_eq!(
            super::deployment_target_version(&strategy, "9.71.2.2"),
            "9.71.2.2"
        );
        Ok(())
    }

    #[test]
    fn no_upgrade_with_equal_manifest_preserves_version_string() -> Result<()> {
        let strategy = UpgradeStrategy::NoUpgrade {
            target_version: "9.71.2.0".parse()?,
        };
        // Config versions are operator-owned strings; do not normalize a
        // three-part version when redeploying the unchanged package.
        assert_eq!(
            super::deployment_target_version(&strategy, "9.71.2"),
            "9.71.2"
        );
        Ok(())
    }

    #[test]
    fn full_upgrade_records_selected_package_version() -> Result<()> {
        let strategy = UpgradeStrategy::FullUpgrade {
            url: String::new(),
            hash: String::new(),
            signature: String::new(),
            target_version: "9.71.3.0".parse()?,
            download_type: client_core::upgrade_strategy::DownloadType::Full,
        };
        assert_eq!(
            super::deployment_target_version(&strategy, "9.71.2.2"),
            "9.71.3.0"
        );
        Ok(())
    }

    #[test]
    fn patch_upgrade_records_selected_package_version() -> Result<()> {
        use client_core::api_types::{PatchOperations, PatchPackageInfo};
        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: None,
                    delete: None,
                },
            },
            target_version: "9.71.2.3".parse()?,
            download_type: client_core::upgrade_strategy::DownloadType::Patch,
        };
        assert_eq!(
            super::deployment_target_version(&strategy, "9.71.2.2"),
            "9.71.2.3"
        );
        Ok(())
    }

    #[test]
    fn no_upgrade_has_no_env_snapshot_to_restore_or_consume() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let env = directory.path().join("operator.env");
        std::fs::write(&env, "EXISTING=operator\n")?;
        let strategy = client_core::upgrade_strategy::UpgradeStrategy::NoUpgrade {
            target_version: "0.0.92.0".parse()?,
        };
        assert!(super::env_snapshot_for_strategy(&strategy, &env)?.is_none());
        assert_eq!(std::fs::read_to_string(&env)?, "EXISTING=operator\n");
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn full_extraction_preserves_nested_selected_env_then_merges_new_keys() -> Result<()> {
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};
        let directory = tempfile::tempdir()?;
        let docker = directory.path().join("docker");
        std::fs::create_dir_all(docker.join("secrets"))?;
        let selected = docker.join("secrets/operator.env");
        std::fs::write(&selected, "EXISTING=operator\n")?;
        std::fs::write(docker.join("secrets/obsolete.conf"), "old")?;
        std::fs::write(docker.join(".env"), "EXISTING=default\n")?;
        let archive = directory.path().join("full.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        for (path, contents) in [
            ("docker/.env", "EXISTING=package\nNEW_KEY=added\n"),
            (
                "docker/secrets/operator.env",
                "package-must-not-replace-operator",
            ),
            ("docker/secrets/new.conf", "new"),
        ] {
            zip.start_file(path, zip::write::SimpleFileOptions::default())?;
            zip.write_all(contents.as_bytes())?;
        }
        zip.finish()?;
        let snapshot = OnlineEnvPreserve::capture(&selected)?;
        let strategy = UpgradeStrategy::FullUpgrade {
            url: String::new(),
            hash: String::new(),
            signature: String::new(),
            target_version: "0.0.92.0".parse()?,
            download_type: DownloadType::Full,
        };
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let extracted =
            crate::utils::extract_docker_service_with_env(&archive, &strategy, &selected).await;
        std::env::set_current_dir(cwd)?;
        extracted?;
        assert_eq!(std::fs::read_to_string(&selected)?, "EXISTING=operator\n");
        assert!(!docker.join("secrets/obsolete.conf").exists());
        assert_eq!(
            std::fs::read_to_string(docker.join("secrets/new.conf"))?,
            "new"
        );
        snapshot.merge_defaults(&super::read_package_env_defaults(&archive)?)?;
        assert_eq!(
            std::fs::read_to_string(&selected)?,
            "EXISTING=operator\nNEW_KEY=added\n"
        );
        assert_eq!(
            std::fs::read_to_string(docker.join(".env"))?,
            "EXISTING=default\nNEW_KEY=added\n"
        );
        Ok(())
    }

    #[tokio::test]
    async fn full_tar_preserves_nested_selected_env_and_merges_unselected_defaults() -> Result<()> {
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};
        let directory = tempfile::tempdir()?;
        let docker = directory.path().join("docker");
        std::fs::create_dir_all(docker.join("secrets"))?;
        let selected = docker.join("secrets/operator.env");
        std::fs::write(&selected, "EXISTING=operator\n")?;
        std::fs::write(docker.join("secrets/obsolete.conf"), "old")?;
        std::fs::write(docker.join(".env"), "EXISTING=default\n")?;
        let archive = directory.path().join("full.tar.gz");
        let encoder = GzEncoder::new(File::create(&archive)?, Compression::default());
        let mut tar = tar::Builder::new(encoder);
        for (path, contents) in [
            ("docker/.env", "EXISTING=package\nNEW_KEY=added\n"),
            (
                "docker/secrets/operator.env",
                "package-must-not-replace-operator",
            ),
            ("docker/secrets/new.conf", "new"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o600);
            header.set_cksum();
            tar.append_data(&mut header, path, contents.as_bytes())?;
        }
        tar.into_inner()?.finish()?;
        let snapshot = OnlineEnvPreserve::capture(&selected)?;
        let strategy = UpgradeStrategy::FullUpgrade {
            url: String::new(),
            hash: String::new(),
            signature: String::new(),
            target_version: "0.0.92.0".parse()?,
            download_type: DownloadType::Full,
        };
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let extracted =
            crate::utils::extract_docker_service_with_env(&archive, &strategy, &selected).await;
        std::env::set_current_dir(cwd)?;
        extracted?;
        assert_eq!(std::fs::read_to_string(&selected)?, "EXISTING=operator\n");
        assert!(!docker.join("secrets/obsolete.conf").exists());
        assert_eq!(
            std::fs::read_to_string(docker.join("secrets/new.conf"))?,
            "new"
        );
        snapshot.merge_defaults(&super::read_package_env_defaults(&archive)?)?;
        assert_eq!(
            std::fs::read_to_string(&selected)?,
            "EXISTING=operator\nNEW_KEY=added\n"
        );
        assert_eq!(
            std::fs::read_to_string(docker.join(".env"))?,
            "EXISTING=default\nNEW_KEY=added\n"
        );
        Ok(())
    }

    /// P1#2 回归：真实 ZIP patch 提取器必须把包内新 .env 键合并进用户旧值
    /// （旧缺陷：解压器跳过已存在的 .env，最后旧文件与自己合并，新键永不落地）
    #[tokio::test]
    async fn patch_extraction_merges_package_env_into_user_values() -> Result<()> {
        use anyhow::Context as _;
        use client_core::api_types::{PatchOperations, PatchPackageInfo, ReplaceOperations};
        use client_core::upgrade_strategy::DownloadType;
        use client_core::upgrade_strategy::UpgradeStrategy;

        let directory = tempfile::tempdir()?;
        let docker_dir = directory.path().join("docker");
        std::fs::create_dir_all(docker_dir.join("config"))?;
        std::fs::write(
            docker_dir.join(".env"),
            "MYSQL_PASSWORD=user-secret\nPORT=8080\n",
        )?;

        let archive_path = directory.path().join("patch.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"MYSQL_PASSWORD=package-default\nNEW_REQUIRED=package-value\n")?;
        zip.start_file(
            "docker/config/app.conf",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(b"content\n")?;
        // C04 契约：patch 必须携带全部关键 schema（缺文件会被提取器硬拒绝）
        for critical in client_core::constants::sql::CRITICAL_UPGRADE_FILES {
            zip.start_file(
                format!("docker/{critical}"),
                zip::write::SimpleFileOptions::default(),
            )?;
            zip.write_all(
                b"USE agent_platform;\nCREATE TABLE `t` (`id` bigint NOT NULL, PRIMARY KEY (`id`));\n",
            )?;
        }
        zip.finish()?;

        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: Some(ReplaceOperations {
                        files: vec![".env".to_string(), "config/app.conf".to_string()],
                        directories: Vec::new(),
                    }),
                    delete: None,
                },
            },
            target_version: "0.0.90.0".parse().context("version")?,
            download_type: DownloadType::Patch,
        };

        // 提取器按相对 CWD 的 docker/ 工作；nextest 每测试独立进程，chdir 安全
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let extraction = crate::utils::extract_docker_service(&archive_path, &strategy).await;
        std::env::set_current_dir(cwd)?;
        extraction?;

        let merged = std::fs::read_to_string(docker_dir.join(".env"))?;
        assert!(
            merged.contains("MYSQL_PASSWORD=user-secret"),
            "用户值必须保留: {merged}"
        );
        assert!(merged.contains("PORT=8080"), "用户值必须保留: {merged}");
        assert!(
            merged.contains("NEW_REQUIRED=package-value"),
            "包内新键必须补齐: {merged}"
        );
        assert!(
            !merged.contains("package-default"),
            "包内占位值不得覆盖用户密钥: {merged}"
        );
        Ok(())
    }

    /// F03 回归：候选 .env 里 `${UNDEFINED}` 与 `KEY= # 行内注释` 都必须按
    /// 真实 Compose 语义解析为空 → 必填键缺失在停服前发现
    #[test]
    fn candidate_preflight_treats_undefined_interpolation_and_inline_comments_as_empty()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker_dir = directory.path().join("docker");
        std::fs::create_dir_all(&docker_dir)?;

        let archive_path = directory.path().join("full.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        zip.start_file(
            "docker-compose.yml",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(
            b"services:\n  backend:\n    environment:\n      - SECRET=${NEW_MUST_SET:?}\n",
        )?;
        // 包内 .env "定义"了该键，但值为未定义引用 / 纯行内注释——真实 Compose 均解析为空
        zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"NEW_MUST_SET=${UNDEFINED_FIXTURE_KEY}\n")?;
        zip.finish()?;

        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let result =
            super::preflight_candidate_package_at(&archive_path, false, &docker_dir.join(".env"));
        std::env::set_current_dir(cwd)?;
        let error = result.expect_err("undefined interpolation must count as empty");
        assert!(
            error.to_string().contains("NEW_MUST_SET"),
            "错误必须指名键: {error}"
        );

        // 行内注释形态
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        zip.start_file(
            "docker-compose.yml",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(
            b"services:\n  backend:\n    environment:\n      - SECRET=${NEW_MUST_SET:?}\n",
        )?;
        zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"NEW_MUST_SET= # fill before upgrade\n")?;
        zip.finish()?;
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let result =
            super::preflight_candidate_package_at(&archive_path, false, &docker_dir.join(".env"));
        std::env::set_current_dir(cwd)?;
        assert!(result.is_err(), "行内注释值必须解析为空并触发必填失败");
        Ok(())
    }

    /// F07 回归：patch 按 manifest 驱动强制更新全部关键引用文件——
    /// 即使 operations 不包含它们，最终磁盘也是目标版本；缺引用文件则硬失败
    #[tokio::test]
    async fn patch_extraction_updates_manifest_referenced_files_beyond_ops() -> Result<()> {
        use anyhow::Context as _;
        use client_core::api_types::{PatchOperations, PatchPackageInfo, ReplaceOperations};
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};

        let directory = tempfile::tempdir()?;
        let docker_dir = directory.path().join("docker");
        std::fs::create_dir_all(docker_dir.join("config"))?;
        // 磁盘上的旧版 schema/bootstrap（将被包内新版覆盖）
        std::fs::write(
            docker_dir.join("config/init_mysql.sql"),
            b"-- old platform schema\n",
        )?;
        std::fs::write(
            docker_dir.join("config/init_mysql_im.sql"),
            b"-- old im schema\n",
        )?;
        std::fs::write(
            docker_dir.join("config/init_mysql_databases.sql"),
            b"-- old bootstrap\n",
        )?;

        let manifest_json = br#"{"contract_version":1,"requires":{"cli_capability":"mysql-schema-manifest-v1"},
"mysql_target":{"service":"mysql","internal_port":3306},"application_connections":[],
"databases":[{"name":"agent_platform","bootstrap_only":false},{"name":"nuwax_im","bootstrap_only":false}],
"bootstrap":{"path":"config/init_mysql_databases.sql","idempotent":true,"initdb_target":"00_init_mysql_databases.sql"},
"permissions":{"path":"config/init_mysql_permissions.sh","user_env":"MYSQL_USER","databases":"bootstrap","initdb_target":"01_init_mysql_permissions.sh"},
"schemas":[
 {"database":"agent_platform","path":"config/init_mysql.sql","initdb_target":"10_init_mysql.sql"},
 {"database":"nuwax_im","path":"config/init_mysql_im.sql","initdb_target":"20_init_mysql_im.sql"}],
"first_install_seeds":[]}"#;
        let new_platform = b"USE agent_platform;\nCREATE TABLE `users_new` (`id` bigint NOT NULL, PRIMARY KEY (`id`));\n";
        let new_im = b"USE `nuwax_im`;\nCREATE TABLE `im_msg_new` (`id` bigint NOT NULL, PRIMARY KEY (`id`));\n";
        let new_bootstrap = b"CREATE DATABASE IF NOT EXISTS `agent_platform` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;\nCREATE DATABASE IF NOT EXISTS `nuwax_im` CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci;\n";
        let new_permissions = b"#!/bin/sh\nexit 0\n";

        let archive_path = directory.path().join("patch.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        for (name, bytes) in [
            (
                "docker/config/mysql-schema-manifest.json",
                &manifest_json[..],
            ),
            ("docker/config/init_mysql_databases.sql", &new_bootstrap[..]),
            (
                "docker/config/init_mysql_permissions.sh",
                &new_permissions[..],
            ),
            ("docker/config/init_mysql.sql", &new_platform[..]),
            ("docker/config/init_mysql_im.sql", &new_im[..]),
            ("docker/config/app.conf", b"content\n"),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(bytes)?;
        }
        let compose = b"services: {}\n";
        zip.start_file(
            "docker/docker-compose.yml",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(compose)?;
        let delivery = test_delivery_manifest(
            compose,
            &[
                ("config/mysql-schema-manifest.json", &manifest_json[..]),
                ("config/init_mysql_databases.sql", &new_bootstrap[..]),
                ("config/init_mysql_permissions.sh", &new_permissions[..]),
                ("config/init_mysql.sql", &new_platform[..]),
                ("config/init_mysql_im.sql", &new_im[..]),
            ],
            &[],
        )?;
        zip.start_file(
            "docker/DELIVERY_MANIFEST.json",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(delivery.as_bytes())?;
        zip.finish()?;

        // ops 只声明 app.conf——schema/manifest 全不在变更清单里
        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: Some(ReplaceOperations {
                        files: vec!["config/app.conf".to_string()],
                        directories: Vec::new(),
                    }),
                    delete: None,
                },
            },
            target_version: "0.0.91.0".parse().context("version")?,
            download_type: DownloadType::Patch,
        };

        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let extraction = crate::utils::extract_docker_service(&archive_path, &strategy).await;
        std::env::set_current_dir(cwd)?;
        extraction.expect("patch extraction must succeed with manifest-driven criticals");

        // 未进 ops 的关键文件全部更新为目标版本
        assert_eq!(
            std::fs::read(docker_dir.join("config/init_mysql.sql"))?,
            &new_platform[..],
            "平台 schema 必须被强制更新"
        );
        assert_eq!(
            std::fs::read(docker_dir.join("config/init_mysql_im.sql"))?,
            &new_im[..],
            "IM schema 必须被强制更新"
        );
        assert_eq!(
            std::fs::read(docker_dir.join("config/init_mysql_databases.sql"))?,
            &new_bootstrap[..],
            "bootstrap 必须被强制更新"
        );
        assert!(
            std::fs::read_to_string(docker_dir.join("config/mysql-schema-manifest.json"))?
                .contains("mysql-schema-manifest-v1")
        );
        Ok(())
    }

    fn test_delivery_manifest(
        compose: &[u8],
        mysql_files: &[(&str, &[u8])],
        artifacts: &[(&str, &[u8])],
    ) -> Result<String> {
        let hash = client_core::device_info::fingerprint::sha256_hex;
        let files: std::collections::BTreeMap<_, _> = mysql_files
            .iter()
            .map(|(path, bytes)| (path.to_string(), hash(bytes)))
            .collect();
        let artifact_hashes: std::collections::BTreeMap<_, _> = artifacts
            .iter()
            .map(|(path, bytes)| (path.to_string(), hash(bytes)))
            .collect();
        let components = if artifacts.is_empty() {
            serde_json::json!({})
        } else {
            serde_json::json!({ "fixture": {
                "version": "fixture", "image_id": format!("sha256:{}", "1".repeat(64)), "config_id": format!("sha256:{}", "2".repeat(64)),
                "source": "registry.fixture/im:latest", "target": "registry.fixture/im:latest", "artifacts": artifact_hashes
            }})
        };
        let mut payload = serde_json::json!({"contract_version":1,"architecture":crate::docker_service::get_system_architecture().as_str(),"components":components,
            "mysql":{"manifest":"config/mysql-schema-manifest.json","files":files}, "compose":{"path":"docker-compose.yml","sha256":hash(compose)}});
        // serde_json's map is sorted by key, matching the producer's canonical form.
        let release = hash(serde_json::to_string(&payload)?.as_bytes());
        payload.as_object_mut().context("payload object")?.insert(
            "release_sha256".to_string(),
            serde_json::Value::String(release),
        );
        Ok(serde_json::to_string(&payload)?)
    }

    #[tokio::test]
    async fn patch_forces_delivery_and_compose_even_when_operations_omit_them() -> Result<()> {
        use anyhow::Context as _;
        use client_core::api_types::{PatchOperations, PatchPackageInfo, ReplaceOperations};
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};
        let directory = tempfile::tempdir()?;
        let docker = directory.path().join("docker");
        std::fs::create_dir_all(docker.join("config"))?;
        std::fs::write(
            docker.join("docker-compose.yml"),
            "services: {old: {image: fixture}}\n",
        )?;
        std::fs::write(docker.join("DELIVERY_MANIFEST.json"), "old release")?;
        let compose = b"services: {}\n";
        let platform = valid_platform_sql().as_bytes();
        let im = valid_im_sql().as_bytes();
        let delivery = test_delivery_manifest(
            compose,
            &[
                ("config/init_mysql.sql", platform),
                ("config/init_mysql_im.sql", im),
            ],
            &[],
        )?;
        let archive_path = directory.path().join("patch.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        for (path, bytes) in [
            ("docker-compose.yml", &compose[..]),
            ("DELIVERY_MANIFEST.json", delivery.as_bytes()),
            ("config/init_mysql.sql", platform),
            ("config/init_mysql_im.sql", im),
        ] {
            zip.start_file(
                format!("docker/{path}"),
                zip::write::SimpleFileOptions::default(),
            )?;
            zip.write_all(bytes)?;
        }
        zip.finish()?;
        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: Some(ReplaceOperations {
                        files: Vec::new(),
                        directories: Vec::new(),
                    }),
                    delete: None,
                },
            },
            target_version: "0.0.92.0".parse().context("version")?,
            download_type: DownloadType::Patch,
        };
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let result = crate::utils::extract_docker_service(&archive_path, &strategy).await;
        std::env::set_current_dir(cwd)?;
        result?;
        assert_eq!(std::fs::read(docker.join("docker-compose.yml"))?, compose);
        assert_eq!(
            std::fs::read_to_string(docker.join("DELIVERY_MANIFEST.json"))?,
            delivery
        );
        let manifest = client_core::container::preflight::parse_delivery_manifest(&delivery)?;
        client_core::container::preflight::verify_delivery_manifest(&manifest, &docker, None)?;
        Ok(())
    }

    #[tokio::test]
    async fn invalid_patch_manifest_fails_before_changing_disk() -> Result<()> {
        use anyhow::Context as _;
        use client_core::api_types::{PatchOperations, PatchPackageInfo, ReplaceOperations};
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};
        let directory = tempfile::tempdir()?;
        let docker = directory.path().join("docker");
        std::fs::create_dir_all(docker.join("config"))?;
        std::fs::write(docker.join("config/app.conf"), "old")?;
        let archive_path = directory.path().join("patch.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        for (path, bytes) in [
            (
                "config/mysql-schema-manifest.json",
                &b"invalid manifest"[..],
            ),
            ("config/app.conf", &b"new"[..]),
            ("config/init_mysql.sql", valid_platform_sql().as_bytes()),
            ("config/init_mysql_im.sql", valid_im_sql().as_bytes()),
        ] {
            zip.start_file(
                format!("docker/{path}"),
                zip::write::SimpleFileOptions::default(),
            )?;
            zip.write_all(bytes)?;
        }
        zip.finish()?;
        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: Some(ReplaceOperations {
                        files: vec!["config/app.conf".to_string()],
                        directories: Vec::new(),
                    }),
                    delete: None,
                },
            },
            target_version: "0.0.92.0".parse().context("version")?,
            download_type: DownloadType::Patch,
        };
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let result = crate::utils::extract_docker_service(&archive_path, &strategy).await;
        std::env::set_current_dir(cwd)?;
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(docker.join("config/app.conf"))?,
            "old"
        );
        Ok(())
    }

    /// P1#3 回归：候选包预检在缺新必填键时失败（旧服务无需停止即可发现）
    #[test]
    fn candidate_package_preflight_rejects_missing_required_keys() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker_dir = directory.path().join("docker");
        std::fs::create_dir_all(&docker_dir)?;
        std::fs::write(docker_dir.join(".env"), "EXISTING=1\n")?;

        let archive_path = directory.path().join("full.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive_path)?);
        zip.start_file(
            "docker-compose.yml",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(
            b"services:\n  backend:\n    environment:\n      - SECRET=${NEW_MUST_SET:?}\n",
        )?;
        zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"OTHER=2\n")?;
        zip.finish()?;

        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let result =
            super::preflight_candidate_package_at(&archive_path, false, &docker_dir.join(".env"));
        std::env::set_current_dir(cwd)?;
        let error = result.expect_err("missing required key must fail the preflight");
        assert!(
            error.to_string().contains("NEW_MUST_SET"),
            "错误必须指名缺失键: {error}"
        );
        Ok(())
    }

    #[test]
    fn offline_legacy_archive_requires_platform_and_validates_present_im() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("bundle.tar.gz");

        // 空包：缺少全部模板
        write_archive(&archive, None, None)?;
        assert!(validate_offline_archive_sql(&archive).is_err());

        // Legacy single-database releases remain supported by the new CLI.
        write_archive(&archive, Some(valid_platform_sql()), None)?;
        validate_offline_archive_sql(&archive)?;

        // Optional templates, when present, must still be valid.
        write_archive(
            &archive,
            Some(valid_platform_sql()),
            Some("CREATE TABLE im_users (id INT);"),
        )?;
        assert!(validate_offline_archive_sql(&archive).is_err());

        // 模板缺 USE（无法归属库）
        write_archive(
            &archive,
            Some("CREATE TABLE users (id INT);"),
            Some(valid_im_sql()),
        )?;
        assert!(validate_offline_archive_sql(&archive).is_err());

        // 两模板齐全且合法
        write_archive(&archive, Some(valid_platform_sql()), Some(valid_im_sql()))?;
        validate_offline_archive_sql(&archive)?;
        Ok(())
    }

    fn write_legacy_zip(path: &Path, entries: &[(&str, &str)]) -> Result<()> {
        let mut archive = zip::ZipWriter::new(File::create(path)?);
        for (name, content) in entries {
            archive.start_file(*name, zip::write::SimpleFileOptions::default())?;
            archive.write_all(content.as_bytes())?;
        }
        archive.finish()?;
        Ok(())
    }

    fn legacy_compose() -> &'static str {
        "services:\n  mysql:\n    image: mysql:8.0\n    volumes:\n      - ./config/init_mysql.sql:/docker-entrypoint-initdb.d/10_init_mysql.sql:ro\n      - ./config/init_mysql_data.sql:/docker-entrypoint-initdb.d/30_data.sql:ro\n"
    }

    #[test]
    fn legacy_full_zip_accepts_single_database_and_checks_mounted_extra_schema() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("full.zip");
        let env = directory.path().join("operator.env");
        write_legacy_zip(
            &archive,
            &[
                ("docker/docker-compose.yml", legacy_compose()),
                ("docker/config/init_mysql.sql", valid_platform_sql()),
                (
                    "docker/config/init_mysql_data.sql",
                    "INSERT INTO users VALUES (1);",
                ),
            ],
        )?;
        validate_offline_archive_sql(&archive)?;
        super::preflight_candidate_package_at(&archive, false, &env)?;
        let aliased =
            legacy_compose().replace("./config/init_mysql.sql", "./config/./init_mysql.sql");
        write_legacy_zip(
            &archive,
            &[
                ("docker/docker-compose.yml", &aliased),
                ("docker/config/init_mysql.sql", valid_platform_sql()),
            ],
        )?;
        super::preflight_candidate_package_at(&archive, false, &env)?;

        let im_compose = format!(
            "{}      - ./config/init_mysql_im.sql:/docker-entrypoint-initdb.d/20_im.sql:ro\n",
            legacy_compose()
        );
        write_legacy_zip(
            &archive,
            &[
                ("docker/docker-compose.yml", &im_compose),
                ("docker/config/init_mysql.sql", valid_platform_sql()),
            ],
        )?;
        assert!(validate_offline_archive_sql(&archive).is_err());
        assert!(super::preflight_candidate_package_at(&archive, false, &env).is_err());
        Ok(())
    }

    #[test]
    fn legacy_no_upgrade_preflight_accepts_single_database_and_rejects_bad_or_missing_im()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("docker");
        std::fs::create_dir_all(root.join("config"))?;
        let compose = root.join("docker-compose.yml");
        let env = root.join(".env");
        std::fs::write(&compose, legacy_compose())?;
        std::fs::write(&env, "MYSQL_DATABASE=agent_platform\n")?;
        std::fs::write(root.join("config/init_mysql.sql"), valid_platform_sql())?;
        super::preflight_current_config(&compose, &env, &root)?;
        std::fs::write(
            root.join("config/init_mysql_im.sql"),
            "CREATE TABLE im_users (id INT);",
        )?;
        assert!(super::preflight_current_config(&compose, &env, &root).is_err());
        std::fs::remove_file(root.join("config/init_mysql_im.sql"))?;
        std::fs::write(
            &compose,
            format!(
                "{}      - ./config/init_mysql_im.sql:/docker-entrypoint-initdb.d/20_im.sql:ro\n",
                legacy_compose()
            ),
        )?;
        assert!(super::preflight_current_config(&compose, &env, &root).is_err());
        std::fs::write(root.join("config/init_mysql_im.sql"), valid_im_sql())?;
        super::preflight_current_config(&compose, &env, &root)?;
        Ok(())
    }

    #[tokio::test]
    async fn legacy_patch_reuses_current_compose_and_force_updates_single_schema() -> Result<()> {
        use client_core::api_types::{PatchOperations, PatchPackageInfo};
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("docker");
        std::fs::create_dir_all(root.join("config"))?;
        let compose = root.join("docker-compose.yml");
        let env = directory.path().join("secrets/operator.env");
        std::fs::create_dir_all(env.parent().context("env parent")?)?;
        std::fs::write(&env, "MYSQL_DATABASE=agent_platform\n")?;
        std::fs::write(&compose, legacy_compose())?;
        std::fs::write(root.join("config/init_mysql.sql"), "old schema")?;
        let archive = directory.path().join("patch.zip");
        write_legacy_zip(
            &archive,
            &[("docker/config/init_mysql.sql", valid_platform_sql())],
        )?;
        super::preflight_candidate_package_with_compose_at(
            &archive,
            true,
            &env,
            Some(&compose),
            &[],
        )?;
        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: None,
                    delete: None,
                },
            },
            target_version: "0.0.90.1".parse()?,
            download_type: DownloadType::Patch,
        };
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let extracted =
            crate::utils::extract_docker_service_with_env(&archive, &strategy, &env).await;
        std::env::set_current_dir(cwd)?;
        extracted?;
        assert_eq!(std::fs::read_to_string(&compose)?, legacy_compose());
        assert_eq!(
            std::fs::read_to_string(root.join("config/init_mysql.sql"))?,
            valid_platform_sql()
        );
        assert!(
            super::preflight_candidate_package_with_compose_at(
                &archive,
                true,
                &env,
                Some(&compose),
                &["docker-compose.yml".to_string()],
            )
            .is_err(),
            "a patch deleting/replacing Compose cannot retain its old contents"
        );
        Ok(())
    }

    #[test]
    fn legacy_patch_rejects_operations_removing_retained_component_entrypoints() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("docker");
        std::fs::create_dir_all(root.join("im-app"))?;
        let compose = root.join("docker-compose.yml");
        let env = directory.path().join("operator.env");
        let im_compose = format!(
            "{}  im:\n    image: im\n    volumes:\n      - ./im-app:/app:ro\n",
            legacy_compose()
        );
        std::fs::write(&compose, im_compose)?;
        for name in [
            "nuwax-im-web-bootstrap.jar",
            "nuwax-im-gateway-bootstrap.jar",
        ] {
            std::fs::write(root.join("im-app").join(name), "jar bytes")?;
        }
        let archive = directory.path().join("patch.zip");
        write_legacy_zip(
            &archive,
            &[("docker/config/init_mysql.sql", valid_platform_sql())],
        )?;
        super::preflight_candidate_package_with_compose_at(
            &archive,
            true,
            &env,
            Some(&compose),
            &[],
        )?;
        for changed in ["im-app", "im-app/nuwax-im-web-bootstrap.jar"] {
            assert!(
                super::preflight_candidate_package_with_compose_at(
                    &archive,
                    true,
                    &env,
                    Some(&compose),
                    &[changed.to_string()],
                )
                .is_err()
            );
        }
        // A sibling entry cannot hide removal of a required jar in a directory mount.
        write_legacy_zip(
            &archive,
            &[
                ("docker/config/init_mysql.sql", valid_platform_sql()),
                ("docker/im-app/readme.txt", "patched readme"),
            ],
        )?;
        assert!(
            super::preflight_candidate_package_with_compose_at(
                &archive,
                true,
                &env,
                Some(&compose),
                &["im-app/nuwax-im-web-bootstrap.jar".to_string()],
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(root.join("im-app/nuwax-im-web-bootstrap.jar"))?,
            "jar bytes"
        );
        write_legacy_zip(
            &archive,
            &[
                ("docker/config/init_mysql.sql", valid_platform_sql()),
                ("docker/im-app/nuwax-im-web-bootstrap.jar", ""),
            ],
        )?;
        assert!(
            super::preflight_candidate_package_with_compose_at(
                &archive,
                true,
                &env,
                Some(&compose),
                &[],
            )
            .is_err(),
            "an explicitly empty replacement cannot fall back to the old jar"
        );
        Ok(())
    }

    #[tokio::test]
    async fn legacy_patch_force_restores_supplied_binary_jar_deleted_without_replace() -> Result<()>
    {
        use client_core::api_types::{PatchOperations, PatchPackageInfo, ReplaceOperations};
        use client_core::upgrade_strategy::{DownloadType, UpgradeStrategy};
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("docker");
        std::fs::create_dir_all(root.join("config"))?;
        std::fs::create_dir_all(root.join("im-app"))?;
        let compose = root.join("docker-compose.yml");
        let env = root.join(".env");
        std::fs::write(
            &compose,
            format!(
                "{}  im:\n    image: im\n    volumes:\n      - ./im-app:/app:ro\n",
                legacy_compose()
            ),
        )?;
        std::fs::write(&env, "MYSQL_DATABASE=agent_platform\n")?;
        std::fs::write(root.join("config/init_mysql.sql"), valid_platform_sql())?;
        let web = "im-app/nuwax-im-web-bootstrap.jar";
        std::fs::write(root.join(web), "old jar")?;
        std::fs::write(
            root.join("im-app/nuwax-im-gateway-bootstrap.jar"),
            "unchanged jar",
        )?;
        let archive = directory.path().join("patch.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        zip.start_file(
            "docker/config/init_mysql.sql",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(valid_platform_sql().as_bytes())?;
        zip.start_file(
            format!("docker/{web}"),
            zip::write::SimpleFileOptions::default(),
        )?;
        let jar = [0x50, 0x4b, 0xff, 0xfe];
        zip.write_all(&jar)?;
        zip.finish()?;
        super::preflight_candidate_package_with_compose_at(
            &archive,
            true,
            &env,
            Some(&compose),
            &[web.to_string()],
        )?;
        let strategy = UpgradeStrategy::PatchUpgrade {
            patch_info: PatchPackageInfo {
                url: String::new(),
                hash: None,
                signature: None,
                notes: None,
                operations: PatchOperations {
                    replace: None,
                    delete: Some(ReplaceOperations {
                        files: vec![web.to_string()],
                        directories: Vec::new(),
                    }),
                },
            },
            target_version: "0.0.90.1".parse()?,
            download_type: DownloadType::Patch,
        };
        let cwd = std::env::current_dir()?;
        std::env::set_current_dir(directory.path())?;
        let extracted =
            crate::utils::extract_docker_service_with_env(&archive, &strategy, &env).await;
        std::env::set_current_dir(cwd)?;
        extracted?;
        assert_eq!(std::fs::read(root.join(web))?, jar);
        assert_eq!(
            std::fs::read_to_string(root.join("im-app/nuwax-im-gateway-bootstrap.jar"))?,
            "unchanged jar"
        );
        Ok(())
    }

    #[test]
    fn legacy_patch_rejects_unsafe_operation_paths_before_retaining_compose() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let compose = directory.path().join("docker-compose.yml");
        std::fs::write(&compose, legacy_compose())?;
        let archive = directory.path().join("patch.zip");
        write_legacy_zip(
            &archive,
            &[("docker/config/init_mysql.sql", valid_platform_sql())],
        )?;
        let env = directory.path().join("operator.env");
        for changed in [
            "config/../docker-compose.yml",
            ".//docker-compose.yml",
            "/docker-compose.yml",
            "C:\\docker-compose.yml",
            ".",
        ] {
            assert!(
                super::preflight_candidate_package_with_compose_at(
                    &archive,
                    true,
                    &env,
                    Some(&compose),
                    &[changed.to_string()],
                )
                .is_err()
            );
        }
        assert_eq!(std::fs::read_to_string(compose)?, legacy_compose());
        Ok(())
    }

    #[test]
    fn legacy_patch_requires_referenced_or_preexisting_im_from_candidate_archive() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("docker");
        std::fs::create_dir_all(root.join("config"))?;
        let compose = root.join("docker-compose.yml");
        let env = directory.path().join("operator.env");
        let archive = directory.path().join("patch.zip");
        write_legacy_zip(
            &archive,
            &[("docker/config/init_mysql.sql", valid_platform_sql())],
        )?;
        std::fs::write(
            &compose,
            format!(
                "{}      - ./config/init_mysql_im.sql:/docker-entrypoint-initdb.d/20_im.sql:ro\n",
                legacy_compose()
            ),
        )?;
        assert!(
            super::preflight_candidate_package_with_compose_at(
                &archive,
                true,
                &env,
                Some(&compose),
                &[],
            )
            .is_err()
        );
        std::fs::write(&compose, legacy_compose())?;
        std::fs::write(root.join("config/init_mysql_im.sql"), valid_im_sql())?;
        assert!(
            super::preflight_candidate_package_with_compose_at(
                &archive,
                true,
                &env,
                Some(&compose),
                &[],
            )
            .is_err()
        );
        write_legacy_zip(
            &archive,
            &[
                ("docker/config/init_mysql.sql", valid_platform_sql()),
                (
                    "docker/config/init_mysql_im.sql",
                    "CREATE TABLE im_users (id INT);",
                ),
            ],
        )?;
        assert!(
            super::preflight_candidate_package_with_compose_at(
                &archive,
                true,
                &env,
                Some(&compose),
                &[],
            )
            .is_err()
        );
        write_legacy_zip(
            &archive,
            &[
                ("docker/config/init_mysql.sql", valid_platform_sql()),
                ("docker/config/init_mysql_im.sql", valid_im_sql()),
            ],
        )?;
        super::preflight_candidate_package_with_compose_at(
            &archive,
            true,
            &env,
            Some(&compose),
            &[],
        )?;
        Ok(())
    }

    #[test]
    fn offline_manifest_uses_declared_schema_paths_and_checks_database_identity() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let archive_path = directory.path().join("bundle.zip");
        let manifest = serde_json::json!({
            "contract_version":1,"requires":{"cli_capability":"mysql-schema-manifest-v1"},
            "mysql_target":{"service":"mysql","internal_port":3306},"application_connections":[],
            "databases":[{"name":"custom_app","bootstrap_only":false}],
            "bootstrap":{"path":"config/bootstrap.sql","idempotent":true,"initdb_target":"00_bootstrap.sql"},
            "permissions":{"path":"config/permissions.sh","user_env":"MYSQL_USER","databases":"bootstrap","initdb_target":"01_permissions.sh"},
            "schemas":[{"database":"custom_app","path":"config/custom-schema.sql","initdb_target":"10_custom.sql"}],
            "first_install_seeds":[]
        });
        let write = |database: &str| -> Result<()> {
            let mut archive = zip::ZipWriter::new(File::create(&archive_path)?);
            archive.start_file(
                "docker/config/mysql-schema-manifest.json",
                zip::write::SimpleFileOptions::default(),
            )?;
            archive.write_all(serde_json::to_string(&manifest)?.as_bytes())?;
            archive.start_file(
                "docker/config/custom-schema.sql",
                zip::write::SimpleFileOptions::default(),
            )?;
            archive.write_all(
                format!("USE {database};\nCREATE TABLE example (id INT);\n").as_bytes(),
            )?;
            archive.finish()?;
            Ok(())
        };
        write("custom_app")?;
        validate_offline_archive_sql(&archive_path)?;
        write("other_app")?;
        assert!(validate_offline_archive_sql(&archive_path).is_err());
        Ok(())
    }

    #[test]
    fn offline_zip_archive_accepts_target_sql() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let archive = directory.path().join("bundle.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        for (name, sql) in [
            ("docker/config/init_mysql.sql", valid_platform_sql()),
            ("docker/config/init_mysql_im.sql", valid_im_sql()),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(sql.as_bytes())?;
        }
        zip.finish()?;
        validate_offline_archive_sql(&archive)?;

        // 归一化后同名的重复模板必须被拒绝（带/不带 docker/ 前缀）
        let duplicated = directory.path().join("duplicate.zip");
        let mut zip = zip::ZipWriter::new(File::create(&duplicated)?);
        for name in ["docker/config/init_mysql.sql", "config/init_mysql.sql"] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())?;
            zip.write_all(valid_platform_sql().as_bytes())?;
        }
        zip.start_file(
            "config/init_mysql_im.sql",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(valid_im_sql().as_bytes())?;
        zip.finish()?;
        assert!(validate_offline_archive_sql(&duplicated).is_err());
        Ok(())
    }

    #[test]
    fn offline_upgrade_preserves_existing_values_and_adds_package_env_defaults() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let docker = directory.path().join("docker");
        std::fs::create_dir(&docker)?;
        std::fs::write(
            docker.join(".env"),
            "# operator config\nMYSQL_PASSWORD=existing-test-value\nFRONTEND_HOST_PORT=8091",
        )?;
        let archive = directory.path().join("package.zip");
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"MYSQL_PASSWORD=package-default\nSURREALDB_USER=package-user\nSURREALDB_PASSWORD=package-password\n")?;
        zip.finish()?;
        let strategy = UpgradeStrategy::FullUpgrade {
            url: String::new(),
            hash: String::new(),
            signature: String::new(),
            target_version: "0.0.108".parse()?,
            download_type: client_core::upgrade_strategy::DownloadType::Full,
        };
        let mut replacement = crate::utils::package_replace::PackageReplacement::prepare(
            &archive,
            &strategy,
            &docker,
            &docker.join(".env"),
            true,
        )?;
        replacement.apply()?;
        replacement.finish()?;
        let merged = std::fs::read_to_string(docker.join(".env"))?;
        assert!(merged.starts_with(
            "# operator config\nMYSQL_PASSWORD=existing-test-value\nFRONTEND_HOST_PORT=8091\n"
        ));
        assert!(merged.contains("SURREALDB_USER=package-user\n"));
        assert!(merged.contains("SURREALDB_PASSWORD=package-password\n"));
        assert!(!merged.contains("MYSQL_PASSWORD=package-default"));
        Ok(())
    }

    #[tokio::test]
    async fn real_candidate_rejection_reuses_the_verified_completed_download() -> Result<()> {
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use std::time::Duration;
        struct Fixture {
            stop: Arc<AtomicBool>,
            thread: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::SeqCst);
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
            }
        }
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("source.zip");
        let mut zip = zip::ZipWriter::new(File::create(&source)?);
        zip.start_file(
            "docker/docker-compose.yml",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(b"services:\n  backend:\n    image: fixture\n    environment:\n      - SECRET=${CODEX_CACHE_PREFLIGHT_REQUIRED:?required}\n")?;
        zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"CODEX_CACHE_PREFLIGHT_REQUIRED=\n")?;
        zip.start_file(
            "docker/config/init_mysql.sql",
            zip::write::SimpleFileOptions::default(),
        )?;
        zip.write_all(valid_platform_sql().as_bytes())?;
        zip.finish()?;
        let body = std::fs::read(&source)?;
        let size = body.len();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/package.zip", listener.local_addr()?);
        listener.set_nonblocking(true)?;
        let get_count = Arc::new(AtomicUsize::new(0));
        let transferred = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_count = get_count.clone();
        let thread_bytes = transferred.clone();
        let thread_stop = stop.clone();
        let thread = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(error) => panic!("fixture accept failed: {error}"),
                };
                stream
                    .set_nonblocking(false)
                    .expect("blocking fixture connection");
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .expect("read timeout");
                let mut request = Vec::new();
                let mut buffer = [0_u8; 2048];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).expect("HTTP request");
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                }
                let get = request.starts_with(b"GET ");
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"cache-preflight-one\"\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).expect("HTTP header");
                if get {
                    thread_count.fetch_add(1, Ordering::SeqCst);
                    stream.write_all(&body).expect("HTTP body");
                    thread_bytes.fetch_add(body.len(), Ordering::SeqCst);
                }
            }
        });
        let fixture = Fixture {
            stop,
            thread: Some(thread),
        };
        let identity = client_core::package_cache::PackageIdentity::new(
            "0.0.108.0",
            client_core::architecture::Architecture::detect().as_str(),
            "full",
            &url,
            None,
        )?;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let api = client_core::api::ApiClient::new();
        let cache = directory.path().join("cache");
        let selected_env = directory.path().join("operator.env");
        for _ in 0..2 {
            let candidate = api.download_service_package(&cache, &identity).await?;
            let error = super::preflight_candidate_package_at(&candidate, false, &selected_env)
                .err()
                .context("The actual candidate preflight must reject the missing key")?;
            assert!(format!("{error:#}").contains("CODEX_CACHE_PREFLIGHT_REQUIRED"));
        }
        assert_eq!(get_count.load(Ordering::SeqCst), 1);
        assert_eq!(transferred.load(Ordering::SeqCst), size);
        drop(fixture);
        Ok(())
    }

    #[test]
    fn deployment_failure_rolls_back_files_only_before_mysql_startup() -> Result<()> {
        for database_started in [false, true] {
            let directory = tempfile::tempdir()?;
            let docker = directory.path().join("docker");
            std::fs::create_dir_all(docker.join("data/mysql"))?;
            std::fs::write(docker.join("data/mysql/canary"), "unchanged database")?;
            std::fs::write(docker.join("docker-compose.yml"), "old compose")?;
            std::fs::write(docker.join(".env"), "OPERATOR=keep\n")?;
            let package = directory.path().join("package.zip");
            let mut zip = zip::ZipWriter::new(File::create(&package)?);
            zip.start_file(
                "docker/docker-compose.yml",
                zip::write::SimpleFileOptions::default(),
            )?;
            zip.write_all(b"new compose")?;
            zip.start_file("docker/.env", zip::write::SimpleFileOptions::default())?;
            zip.write_all(b"NEW_KEY=added\n")?;
            zip.finish()?;
            let strategy = UpgradeStrategy::FullUpgrade {
                url: String::new(),
                hash: String::new(),
                signature: String::new(),
                target_version: "0.0.108".parse()?,
                download_type: client_core::upgrade_strategy::DownloadType::Full,
            };
            let mut replacement = crate::utils::package_replace::PackageReplacement::prepare(
                &package,
                &strategy,
                &docker,
                &docker.join(".env"),
                true,
            )?;
            replacement.apply()?;
            let error = super::finish_package_deployment(
                Some(replacement),
                Err(anyhow::anyhow!("injected deployment failure")),
                database_started,
            )
            .err()
            .context("injected deployment failure must propagate")?;
            assert_eq!(
                std::fs::read_to_string(docker.join("data/mysql/canary"))?,
                "unchanged database"
            );
            if database_started {
                assert_eq!(
                    std::fs::read_to_string(docker.join("docker-compose.yml"))?,
                    "new compose"
                );
                assert!(format!("{error:#}").contains("MySQL startup"));
                assert_eq!(std::fs::read_dir(directory.path())?.count(), 3);
            } else {
                assert_eq!(
                    std::fs::read_to_string(docker.join("docker-compose.yml"))?,
                    "old compose"
                );
                assert_eq!(
                    std::fs::read_to_string(docker.join(".env"))?,
                    "OPERATOR=keep\n"
                );
                assert!(format!("{error:#}").contains("previous managed files restored"));
                assert_eq!(std::fs::read_dir(directory.path())?.count(), 2);
            }
        }
        Ok(())
    }

    #[test]
    fn added_table_names_are_extracted_from_diff_comments() {
        let diff = "-- Database schema diff SQL\n\
                    -- Added table: calendar_event\n\
                    CREATE TABLE `calendar_event` (id INT);\n\
                    -- Modified table: user\n\
                    -- Added table: calendar_event_participant\n";
        assert_eq!(
            added_table_names_from_diff(diff),
            vec!["calendar_event", "calendar_event_participant"]
        );
    }

    #[test]
    fn empty_diff_archive_note_is_self_explanatory() {
        let note = render_no_diff_note(
            "agent_platform: 无变更",
            &["agent_platform".to_string(), "nuwax_im".to_string()],
        );
        assert!(note.contains("No executable database schema differences detected"));
        assert!(note.contains("Databases checked: agent_platform, nuwax_im"));
        assert!(note.contains("target schema templates"));
    }

    #[test]
    fn migration_report_is_written_and_updated_at_each_stage() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let manual = vec![Path::new("/tmp/manual.sql").to_path_buf()];
        let mut report = MigrationReport::new(Path::new("/tmp/package/docker"), &manual);
        report.write(directory.path());
        let path = directory
            .path()
            .join(client_core::constants::sql::MIGRATION_REPORT_FILE);
        let started: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(started["status"], "running");
        assert_eq!(started["stage"], "preparing");
        assert_eq!(started["schema_source"], "manual_sql_files");
        assert_eq!(
            started["manual_sql_files"],
            serde_json::json!(["/tmp/manual.sql"])
        );

        report.mark(directory.path(), "live_diff_generated");
        report.finish(directory.path(), "succeeded", None);
        let finished: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(finished["status"], "succeeded");
        assert_eq!(finished["stage"], "live_diff_generated");
        assert!(finished["finished_at"].is_string());
        assert!(finished["error"].is_null());
        Ok(())
    }

    #[test]
    fn verification_failure_message_lists_missing_objects() {
        let report = SchemaVerificationReport {
            passed: false,
            checked_tables: 10,
            checked_columns: 20,
            missing_tables: vec!["agent_platform.calendar_event".to_string()],
            missing_columns: vec!["agent_platform.user.local_id".to_string()],
        };
        let message = report.failure_message();
        assert!(message.contains("1 missing table(s)"));
        assert!(message.contains("1 missing column(s)"));
        assert!(message.contains("agent_platform.calendar_event"));
        assert!(message.contains("agent_platform.user.local_id"));
        assert!(message.contains("migration_report.json"));
    }

    #[test]
    fn manual_schema_files_parse_and_reject_duplicate_database() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let schema = "USE `agent_platform`;\nCREATE TABLE `t_demo` (`id` BIGINT NOT NULL, PRIMARY KEY (`id`));\n";
        let first = directory.path().join("first.sql");
        let second = directory.path().join("second.sql");
        std::fs::write(&first, schema)?;
        std::fs::write(&second, schema)?;

        let parsed = parse_manual_schema_files(std::slice::from_ref(&first))?;
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].2.database, "agent_platform");
        assert_eq!(parsed[0].2.tables.len(), 1);

        let error = parse_manual_schema_files(&[first, second])
            .err()
            .context("duplicate database files must be rejected")?;
        assert!(format!("{error:#}").contains("target the same database `agent_platform`"));
        Ok(())
    }

    #[test]
    fn manual_schema_file_rejects_missing_use_statement() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("bad.sql");
        std::fs::write(&path, "CREATE TABLE `t_demo` (`id` INT);\n")?;
        let error = parse_manual_schema_files(&[path])
            .err()
            .context("manual SQL file without USE must be rejected")?;
        assert!(format!("{error:#}").contains("USE statement"));
        Ok(())
    }
}
