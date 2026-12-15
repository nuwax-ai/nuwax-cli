//! `pkg-registry` 命令：离线包私服（npm / PyPI）的安装、启停与校验。
//!
//! 不依赖 CliApp / 业务数据库，在 `main.rs` 中特判分发（同 `device-info` / `diff-sql`）。
//!
//! 设计约定（方案 §18.4）：
//! - **默认不需要 root**，不自动提权；不可写时明确报错并提示用 `sudo nuwax-cli`。
//! - **Windows 暂不支持**：入口显式拒绝（文件权限无法保留会导致 devpi 静默起不来）。
//! - **tar 解包保留 mode**；校验失败/替换失败必须回滚，不能静默继续。
//! - **私有包保护**：更新时保留客户自己发布的 `@nuwax/*`。

use anyhow::{Context, Result, bail};
use client_core::constants::pkg_registry as consts;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

use crate::cli::PkgRegistryCommand;
use crate::docker_service::pkg_registry::PkgRegistry;
use crate::utils::pkg_registry_bundle as bundle;

/// 命令入口
pub async fn run_pkg_registry(cmd: PkgRegistryCommand) -> Result<()> {
    ensure_supported_platform()?;
    match cmd {
        PkgRegistryCommand::Install {
            bundle,
            mode,
            force,
        } => install(&bundle, mode.as_deref(), force, false).await,
        PkgRegistryCommand::Update { bundle, data_only } => {
            install(&bundle, None, true, data_only).await
        }
        PkgRegistryCommand::Status => status().await,
        PkgRegistryCommand::Start => start().await,
        PkgRegistryCommand::Stop => stop().await,
        PkgRegistryCommand::Restart => restart().await,
        PkgRegistryCommand::Verify { bundle: path } => verify(path.as_deref()).await,
        PkgRegistryCommand::Uninstall { purge_data } => uninstall(purge_data).await,
    }
}

/// Windows 显式拒绝（§18.4 ⑥）
#[cfg(windows)]
fn ensure_supported_platform() -> Result<()> {
    bail!(
        "pkg-registry 暂不支持 Windows。\n  \
         原因: Windows 无法保留文件权限（devpi 的 .nodeinfo 需要 0600），\n        \
         会导致 devpi 启动失败且难以排查。\n  \
         请在 macOS / Linux 上部署。"
    )
}

#[cfg(not(windows))]
fn ensure_supported_platform() -> Result<()> {
    Ok(())
}

/// 目标路径可写性预检：不自动 sudo，把选择权交给用户
fn ensure_writable(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let probe = path.join(".pkg-registry-write-probe");
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => bail!(
            "无写权限: {path}\n  \
             原因: 该目录可能由容器以 root 写出（{err}）。\n  \
             请改用: sudo nuwax-cli pkg-registry <子命令> ...\n  \
             （本命令不会自动提权）",
            path = path.display(),
            err = e
        ),
    }
}

fn now_marker() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .to_string()
}

async fn install(
    bundle_path: &Path,
    mode: Option<&str>,
    _force: bool,
    data_only_requested: bool,
) -> Result<()> {
    if let Some(m) = mode
        && m != "offline"
        && m != "online"
    {
        bail!("无效的 --mode: {m}（可选 offline / online）");
    }

    // 1. 先校验 bundle（不产生任何副作用）
    bundle::verify_sha256(bundle_path)?;
    let manifest = bundle::read_manifest_from_archive(bundle_path)?;
    crate::utils::validate_archive_paths(bundle_path)?;
    println!(
        "bundle 校验通过: version={} arch={} schema=v{}",
        manifest.bundle_version, manifest.arch, manifest.schema_version
    );
    // 显式 --data-only，或 bundle 本身不含镜像（data-only bundle）都走数据更新路径
    let data_only = data_only_requested || manifest.images.is_empty();

    // 2. 准备根目录 + 权限预检（在任何破坏性动作之前）
    let reg = PkgRegistry::new()?;
    let root = reg.root().to_path_buf();
    fs::create_dir_all(&root).with_context(|| format!("创建私服目录失败: {}", root.display()))?;
    ensure_writable(&root)?;
    let data_dir = reg.data_dir();
    if data_dir.exists() {
        ensure_writable(&data_dir)?;
    }

    // 3. 暂存目录（与目标 data 同盘 → rename 原子）
    let staging = root.join(format!("{}{}", consts::STAGING_PREFIX, std::process::id()));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging)
        .with_context(|| format!("创建暂存目录失败: {}", staging.display()))?;

    let result = if data_only {
        update_data_only(&reg, &manifest, bundle_path, &staging).await
    } else {
        install_staged(&reg, &manifest, bundle_path, &staging, mode).await
    };
    // 无论成败都清理暂存目录（失败时尽量保留错误上下文）
    let _ = fs::remove_dir_all(&staging);
    result
}

async fn install_staged(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    bundle_path: &Path,
    staging: &Path,
    mode: Option<&str>,
) -> Result<()> {
    // 4. 解包（tar 保留 mode —— 解决 devpi .nodeinfo 0600 问题）
    bundle::extract_bundle(bundle_path, staging)?;

    // 5. staging 数据完整性校验
    let staged_data = staging.join(consts::DATA_DIR_NAME);
    let counts = bundle::check_data_integrity(&staged_data)?;
    println!(
        "数据校验通过: npm 包 {} / devpi 文件 {}（wheel {}）",
        counts.npm_packages, counts.devpi_files, counts.devpi_wheels
    );

    // 6. 加载镜像（先于数据切换，避免数据就绪但镜像缺失）
    if manifest.images.is_empty() {
        bail!(
            "manifest 未声明任何镜像（images 为空）。\n  \
             如果是 data-only bundle，请使用: nuwax-cli pkg-registry update --bundle <path> --data-only\n  \
             首次安装请使用含 images 的完整 bundle。"
        );
    }
    for img in &manifest.images {
        let tar = staging.join(&img.tar);
        if !tar.is_file() {
            bail!("bundle 缺少镜像 tar: {}", img.tar);
        }
        let loaded = reg.load_image_tar(&tar).await?;
        info!("镜像已载入: {} ({})", img.tar, loaded);
    }

    // 6.1 devpi entrypoint 版本自检（§17.4 ②：镜像未重建会让 offline 模式静默失效）
    if let Some(devpi_img) = manifest.images.iter().find(|i| i.image.contains("devpi")) {
        verify_devpi_entrypoint(&devpi_img.image, &manifest.devpi_entrypoint_sha256)?;
    }

    // 7. 停旧服务 → 合并私有包 → 原子替换 data/
    let backup = replace_data_with_staging(reg, &staged_data).await?;
    let data_dir = reg.data_dir();
    let rollback_data = |data_dir: &Path, backup: &Option<PathBuf>| {
        let _ = fs::remove_dir_all(data_dir);
        if let Some(b) = backup {
            let _ = fs::rename(b, data_dir);
        }
    };

    // 10. 写入 compose 源（src/）—— 失败则回滚 data
    let src_dir = staging.join("src");
    if let Err(e) = bundle::copy_src_tree(&src_dir, reg.root()) {
        rollback_data(&data_dir, &backup);
        return Err(e);
    }
    if !reg.env_path().is_file() {
        // bundle 里只带 .env.offline.example（真实 .env.offline 不入库/随客户改），
        // 首次安装时从模板生成
        let example = reg.root().join(".env.offline.example");
        if example.is_file() {
            fs::copy(&example, reg.env_path())
                .context("从 .env.offline.example 生成 .env.offline 失败")?;
            println!(
                "已从 .env.offline.example 生成 {}\n   请按需修改其中的端口与 DEVPI_ROOT_PASSWORD",
                reg.env_path().display()
            );
        } else {
            rollback_data(&data_dir, &backup);
            bail!("bundle src/ 缺少 .env.offline / .env.offline.example（离线配置模板）");
        }
    }

    // 11. --mode 覆盖（仅显式传入时）
    if let Some(m) = mode {
        apply_mode(&reg.env_path(), m)?;
    }

    // 12. 落盘 manifest（供 verify 使用）
    let staged_manifest = staging.join("manifest.json");
    if staged_manifest.is_file() {
        fs::copy(&staged_manifest, reg.root().join("manifest.json"))
            .context("写入已安装 manifest.json 失败")?;
    }

    // 13. 启动
    reg.up().await?;

    println!(
        "✅ 包私服已启动 (project={}, dir={})",
        consts::PROJECT_NAME,
        reg.root().display()
    );
    if let Some(b) = &backup {
        println!("   旧数据已备份到: {}", b.display());
    }
    Ok(())
}

/// 停旧服务 → 合并私有包 → 原子替换 data/。返回旧数据的备份路径（若有旧数据）。
async fn replace_data_with_staging(
    reg: &PkgRegistry,
    staged_data: &Path,
) -> Result<Option<PathBuf>> {
    // 停止已在运行的旧服务（仅在 compose 与 .env.offline 都存在时才是完整安装）
    if reg.compose_path().exists()
        && reg.env_path().exists()
        && let Err(e) = reg.down().await
    {
        warn!("停止旧的私服服务失败（继续）: {e:#}");
    }

    // 私有包保护：把旧数据里的 @nuwax/* 补回 staging 数据
    let data_dir = reg.data_dir();
    if data_dir.exists() {
        let restored =
            bundle::merge_private_packages(&data_dir, staged_data, consts::PRIVATE_NPM_SCOPE)?;
        if !restored.is_empty() {
            println!(
                "已保留客户私有包 {} 个: {}",
                restored.len(),
                restored.join(", ")
            );
        }
    }

    // 原子替换 data/（失败回滚）
    let backup = reg
        .root()
        .join(format!("{}{}", consts::BACKUP_PREFIX, now_marker()));
    let had_old = data_dir.exists();
    if had_old {
        fs::rename(&data_dir, &backup)
            .with_context(|| format!("移动旧数据到备份失败: {}", data_dir.display()))?;
    }
    if let Err(e) = fs::rename(staged_data, &data_dir) {
        if had_old {
            let _ = fs::rename(&backup, &data_dir);
        }
        return Err(e).with_context(|| format!("替换数据目录失败: {}", data_dir.display()));
    }
    Ok(had_old.then_some(backup))
}

/// 只更新离线数据（data-only）：不加载镜像、不重写 compose 源、不动 `.env.offline`。
async fn update_data_only(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    bundle_path: &Path,
    staging: &Path,
) -> Result<()> {
    // 数据更新要求私服已安装（compose + .env.offline 在）
    reg.ensure_installed()?;

    // 解包（tar 保留 mode）+ staging 完整性校验
    bundle::extract_bundle(bundle_path, staging)?;
    let staged_data = staging.join(consts::DATA_DIR_NAME);
    let counts = bundle::check_data_integrity(&staged_data)?;
    println!(
        "数据校验通过: npm 包 {} / devpi 文件 {}（wheel {}）",
        counts.npm_packages, counts.devpi_files, counts.devpi_wheels
    );

    // 停旧服务 → 合并私有包 → 原子替换 data/（不动镜像、src、.env、已安装 manifest）
    let backup = replace_data_with_staging(reg, &staged_data).await?;

    reg.up().await?;
    println!(
        "✅ 离线数据已更新（仅替换 data/，镜像与配置未改动）bundle version={} data_rev={}",
        manifest.bundle_version, manifest.data_rev
    );
    if let Some(b) = &backup {
        println!("   旧数据已备份到: {}", b.display());
    }
    Ok(())
}

/// 把 `--mode` 写进 `.env.offline`（同时联动 `VERDACCIO_CONFIG` 两档配置）
fn apply_mode(env_path: &Path, mode: &str) -> Result<()> {
    let content = fs::read_to_string(env_path)
        .with_context(|| format!("读取配置失败: {}", env_path.display()))?;
    let config_file = if mode == "offline" {
        "config-offline.yaml"
    } else {
        "config.yaml"
    };
    let mut out = String::new();
    let mut saw_mode = false;
    let mut saw_config = false;
    for line in content.lines() {
        if line.starts_with("REGISTRY_MODE=") {
            out.push_str(&format!("REGISTRY_MODE={mode}\n"));
            saw_mode = true;
        } else if line.starts_with("VERDACCIO_CONFIG=") {
            out.push_str(&format!("VERDACCIO_CONFIG={config_file}\n"));
            saw_config = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !saw_mode {
        out.push_str(&format!("REGISTRY_MODE={mode}\n"));
    }
    if !saw_config {
        out.push_str(&format!("VERDACCIO_CONFIG={config_file}\n"));
    }
    fs::write(env_path, out).with_context(|| format!("写入配置失败: {}", env_path.display()))?;
    Ok(())
}

/// 校验 devpi 镜像内 entrypoint 与 manifest 记录一致
fn verify_devpi_entrypoint(image: &str, expected_sha: &str) -> Result<()> {
    if expected_sha.trim().is_empty() {
        warn!("manifest 未提供 devpi entrypoint 校验和，跳过版本自检");
        return Ok(());
    }
    let output = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--entrypoint",
            "sha256sum",
            image,
            "/usr/local/bin/entrypoint.sh",
        ])
        .output()
        .context("执行 devpi entrypoint 自检失败（docker run）")?;
    if !output.status.success() {
        bail!(
            "devpi entrypoint 自检失败: docker 退出码 {:?}\n{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let actual = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string();
    if actual != expected_sha {
        bail!(
            "devpi 镜像内 entrypoint 与 manifest 不一致 —— 镜像可能在修改 entrypoint 之前构建（offline 模式会静默失效）\n  \
             期望: {expected_sha}\n  实际: {actual}\n  镜像: {image}"
        );
    }
    Ok(())
}

async fn status() -> Result<()> {
    let reg = PkgRegistry::new()?;
    if !reg.compose_path().exists() {
        println!("包私服未安装（缺少 {}）", reg.compose_path().display());
        return Ok(());
    }
    reg.ensure_installed()?;
    let services = reg.status().await?;
    println!("包私服状态 (project={}):", consts::PROJECT_NAME);
    for s in &services {
        println!("  {:<10} {:?}  {}", s.name, s.status, s.image);
    }
    Ok(())
}

async fn start() -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    reg.up().await?;
    println!("✅ 包私服已启动");
    Ok(())
}

async fn stop() -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    reg.down().await?;
    println!("包私服已停止（数据保留）");
    Ok(())
}

async fn restart() -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    reg.restart().await?;
    println!("✅ 包私服已重启");
    Ok(())
}

async fn verify(bundle_path: Option<&Path>) -> Result<()> {
    if let Some(b) = bundle_path {
        bundle::verify_sha256(b)?;
        let m = bundle::read_manifest_from_archive(b)?;
        crate::utils::validate_archive_paths(b)?;
        println!(
            "bundle 校验通过: version={} arch={} schema=v{}",
            m.bundle_version, m.arch, m.schema_version
        );
        return Ok(());
    }

    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    let counts = bundle::check_data_integrity(&reg.data_dir())?;
    println!(
        "数据完整性: npm 包 {} / devpi 文件 {}（wheel {}）",
        counts.npm_packages, counts.devpi_files, counts.devpi_wheels
    );
    let mf = reg.root().join("manifest.json");
    if mf.is_file() {
        println!("已安装 manifest: {}", mf.display());
    } else {
        warn!("缺少已安装 manifest.json: {}", mf.display());
    }
    Ok(())
}

async fn uninstall(purge_data: bool) -> Result<()> {
    let reg = PkgRegistry::new()?;
    if reg.compose_path().is_file() {
        reg.down().await?;
    }
    if purge_data {
        let data = reg.data_dir();
        if data.exists() {
            ensure_writable(&data)?;
            fs::remove_dir_all(&data)
                .with_context(|| format!("删除数据目录失败: {}", data.display()))?;
            println!("已删除数据目录 {}", data.display());
        }
    }
    println!("包私服容器已停止并移除（数据目录未删除；如需删除请加 --purge-data）");
    Ok(())
}
