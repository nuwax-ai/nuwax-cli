//! `pkg-registry` 命令：离线包私服（npm / PyPI）的安装、启停与校验。
//!
//! 不依赖 CliApp / 业务数据库，在 `main.rs` 中特判分发（同 `device-info` / `diff-sql`）。
//!
//! 两种离线包（manifest `kind` 区分）：
//! - **registry**（软件包）：`images/` + `src/` → `install --package` / `update --package`
//! - **data**（数据包）：`data/` → `install --data` / `update-data`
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
            package,
            data,
            mode,
            force,
        } => install(&package, data.as_deref(), mode.as_deref(), force).await,
        PkgRegistryCommand::Update { package } => update_package(&package).await,
        PkgRegistryCommand::UpdateData { bundle } => update_data(&bundle).await,
        PkgRegistryCommand::Export {
            out_dir,
            data_rev,
            arch,
        } => export(out_dir.as_deref(), data_rev.as_deref(), arch.as_deref()).await,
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

/// 在私服根目录下创建暂存目录（与目标 data 同盘 → rename 原子）
fn make_staging(reg: &PkgRegistry) -> Result<PathBuf> {
    let staging = reg
        .root()
        .join(format!("{}{}", consts::STAGING_PREFIX, std::process::id()));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging)
        .with_context(|| format!("创建暂存目录失败: {}", staging.display()))?;
    Ok(staging)
}

/// 校验 sha256 + manifest + 归档路径安全，返回 manifest
fn verify_bundle_file(bundle_path: &Path) -> Result<bundle::BundleManifest> {
    bundle::verify_sha256(bundle_path)?;
    let manifest = bundle::read_manifest_from_archive(bundle_path)?;
    crate::utils::validate_archive_paths(bundle_path)?;
    println!(
        "bundle 校验通过: kind={} version={} arch={} schema=v{}",
        manifest.kind_label(),
        manifest.bundle_version,
        manifest.arch,
        manifest.schema_version
    );
    Ok(manifest)
}

/// 停止已在运行的旧服务（仅在 compose 与 .env.offline 都存在时才是完整安装）
async fn stop_if_running(reg: &PkgRegistry) {
    if reg.compose_path().exists()
        && reg.env_path().exists()
        && let Err(e) = reg.down().await
    {
        warn!("停止旧的私服服务失败（继续）: {e:#}");
    }
}

/// 首次安装：软件包（images + src）+ 可选数据包（data）
async fn install(
    package_path: &Path,
    data_path: Option<&Path>,
    mode: Option<&str>,
    _force: bool,
) -> Result<()> {
    if let Some(m) = mode
        && m != "offline"
        && m != "online"
    {
        bail!("无效的 --mode: {m}（可选 offline / online）");
    }

    // 1. 先校验（不产生任何副作用）
    let manifest = verify_bundle_file(package_path)?;
    if manifest.is_data() {
        bail!(
            "--package 需要「镜像仓库软件包」(kind=registry)，传入的是数据包。\n  \
             数据包请使用: nuwax-cli pkg-registry update-data --bundle <path>"
        );
    }
    if manifest.images.is_empty() {
        bail!("软件包 manifest 未声明任何镜像（images 为空）");
    }
    if let Some(d) = data_path {
        let dm = verify_bundle_file(d)?;
        if !dm.is_data() {
            bail!(
                "--data 需要「离线数据包」(kind=data)，传入的是软件包。\n  \
                 请分别传入: --package <软件包> --data <数据包>"
            );
        }
    }

    // 2. 根目录 + 权限预检
    let reg = PkgRegistry::new()?;
    let root = reg.root().to_path_buf();
    fs::create_dir_all(&root).with_context(|| format!("创建私服目录失败: {}", root.display()))?;
    ensure_writable(&root)?;
    let data_dir = reg.data_dir();
    if data_dir.exists() {
        ensure_writable(&data_dir)?;
    }

    // 3. 暂存 + 执行
    let staging = make_staging(&reg)?;
    let result = install_staged(&reg, &manifest, package_path, data_path, &staging, mode).await;
    let _ = fs::remove_dir_all(&staging);
    result
}

async fn install_staged(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    package_path: &Path,
    data_path: Option<&Path>,
    staging: &Path,
    mode: Option<&str>,
) -> Result<()> {
    // 4. 解包软件包（tar 保留 mode）
    bundle::extract_bundle(package_path, staging)?;

    // 5. 加载镜像 + entrypoint 版本自检
    for img in &manifest.images {
        let tar = staging.join(&img.tar);
        if !tar.is_file() {
            bail!("软件包缺少镜像 tar: {}", img.tar);
        }
        let loaded = reg.load_image_tar(&tar).await?;
        info!("镜像已载入: {} ({})", img.tar, loaded);
    }
    if let Some(devpi_img) = manifest.images.iter().find(|i| i.image.contains("devpi")) {
        verify_devpi_entrypoint(&devpi_img.image, &manifest.devpi_entrypoint_sha256)?;
    }

    // 6. 若提供数据包：解包到 staging 并做完整性校验（在任何破坏性动作之前）
    let staged_data = if let Some(dp) = data_path {
        let data_staging = staging.join("data-pkg");
        bundle::extract_bundle(dp, &data_staging)?;
        let sd = data_staging.join(consts::DATA_DIR_NAME);
        let counts = bundle::check_data_integrity(&sd)?;
        println!(
            "数据校验通过: npm 包 {} / devpi 文件 {}（wheel {}）",
            counts.npm_packages, counts.devpi_files, counts.devpi_wheels
        );
        Some(sd)
    } else {
        None
    };

    // 7. 停旧服务
    stop_if_running(reg).await;

    // 8. 数据目录：有数据包 → 合并私有包 + 替换内容；否则保留已有 / 新建空目录
    let data_dir = reg.data_dir();
    let backup = if let Some(sd) = &staged_data {
        replace_data_with_staging(reg, sd).await?
    } else {
        if !data_dir.exists() {
            // 先建好 bind mount 源目录，避免 docker compose 以 root 身份创建
            fs::create_dir_all(data_dir.join("verdaccio"))
                .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;
            fs::create_dir_all(data_dir.join("devpi"))?;
            println!(
                "未提供 --data：已初始化空数据目录（可稍后 update-data 导入）{}",
                data_dir.display()
            );
        }
        None
    };

    let rollback_data = |data_dir: &Path, backup: &Option<PathBuf>| {
        if let Some(b) = backup
            && let Ok(entries) = fs::read_dir(b)
        {
            for entry in entries.flatten() {
                let target = data_dir.join(entry.file_name());
                let _ = bundle::restore_dir_children(&target, &entry.path());
            }
        }
    };

    // 9. 写入 compose 源（src/）—— 失败则回滚数据替换
    let src_dir = staging.join("src");
    if let Err(e) = bundle::copy_src_tree(&src_dir, reg.root()) {
        rollback_data(&data_dir, &backup);
        return Err(e);
    }
    if !reg.env_path().is_file() {
        // 包里只带 .env.offline.example（真实 .env.offline 不入库/随客户改），首次安装时生成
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
            bail!("软件包 src/ 缺少 .env.offline / .env.offline.example（离线配置模板）");
        }
    }

    // 10. --mode 覆盖（仅显式传入时）
    if let Some(m) = mode {
        apply_mode(&reg.env_path(), m)?;
    }

    // 11. 落盘软件包 manifest（供 verify 使用）
    let staged_manifest = staging.join("manifest.json");
    if staged_manifest.is_file() {
        fs::copy(&staged_manifest, reg.root().join("manifest.json"))
            .context("写入已安装 manifest.json 失败")?;
    }

    // 12. 启动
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

/// 软件包更新：重载镜像 + 重写 compose 源（数据目录原样保留）
async fn update_package(package_path: &Path) -> Result<()> {
    let manifest = verify_bundle_file(package_path)?;
    if manifest.is_data() {
        bail!(
            "update 需要「镜像仓库软件包」(kind=registry)，传入的是数据包。\n  \
             数据包请使用: nuwax-cli pkg-registry update-data --bundle <path>"
        );
    }
    if manifest.images.is_empty() {
        bail!("软件包 manifest 未声明任何镜像（images 为空）");
    }

    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    ensure_writable(reg.root())?;

    let staging = make_staging(&reg)?;
    let result = update_package_staged(&reg, &manifest, package_path, &staging).await;
    let _ = fs::remove_dir_all(&staging);
    result
}

async fn update_package_staged(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    package_path: &Path,
    staging: &Path,
) -> Result<()> {
    bundle::extract_bundle(package_path, staging)?;

    for img in &manifest.images {
        let tar = staging.join(&img.tar);
        if !tar.is_file() {
            bail!("软件包缺少镜像 tar: {}", img.tar);
        }
        let loaded = reg.load_image_tar(&tar).await?;
        info!("镜像已载入: {} ({})", img.tar, loaded);
    }
    if let Some(devpi_img) = manifest.images.iter().find(|i| i.image.contains("devpi")) {
        verify_devpi_entrypoint(&devpi_img.image, &manifest.devpi_entrypoint_sha256)?;
    }

    // 先停服务再重写 compose 源：镜像/配置（mounted 的 verdaccio config 等）要重新加载，
    // 仅靠 compose up -d 在 compose 规格未变时不会重建容器
    stop_if_running(reg).await;

    // 只重写 compose 源（src/），数据目录原样保留；已有 .env.offline 不覆盖
    bundle::copy_src_tree(&staging.join("src"), reg.root())?;
    if !reg.env_path().is_file() {
        bail!("软件包 src/ 缺少 .env.offline / .env.offline.example（离线配置模板）");
    }

    let staged_manifest = staging.join("manifest.json");
    if staged_manifest.is_file() {
        fs::copy(&staged_manifest, reg.root().join("manifest.json"))
            .context("写入已安装 manifest.json 失败")?;
    }

    // docker compose up -d 会按配置变化重建容器；数据卷不变
    reg.up().await?;
    println!(
        "✅ 镜像仓库软件已更新（数据未改动）version={} arch={}",
        manifest.bundle_version, manifest.arch
    );
    Ok(())
}

/// 数据包更新：只替换 data/（不动镜像、src、.env、已安装 manifest）
async fn update_data(bundle_path: &Path) -> Result<()> {
    let manifest = verify_bundle_file(bundle_path)?;
    if !manifest.is_data() {
        bail!(
            "update-data 需要「离线数据包」(kind=data)，传入的是软件包。\n  \
             软件包请使用: nuwax-cli pkg-registry install --package <path> 或 update --package <path>"
        );
    }

    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    let data_dir = reg.data_dir();
    if data_dir.exists() {
        ensure_writable(&data_dir)?;
    }

    let staging = make_staging(&reg)?;
    let result = update_data_staged(&reg, &manifest, bundle_path, &staging).await;
    let _ = fs::remove_dir_all(&staging);
    result
}

async fn update_data_staged(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    bundle_path: &Path,
    staging: &Path,
) -> Result<()> {
    bundle::extract_bundle(bundle_path, staging)?;
    let staged_data = staging.join(consts::DATA_DIR_NAME);
    let counts = bundle::check_data_integrity(&staged_data)?;
    println!(
        "数据校验通过: npm 包 {} / devpi 文件 {}（wheel {}）",
        counts.npm_packages, counts.devpi_files, counts.devpi_wheels
    );

    stop_if_running(reg).await;
    let backup = replace_data_with_staging(reg, &staged_data).await?;

    reg.up().await?;
    println!(
        "✅ 离线数据已更新（仅替换 data/，镜像与配置未改动）data_rev={}",
        manifest.data_rev
    );
    if let Some(b) = &backup {
        println!("   旧数据已备份到: {}", b.display());
    }
    Ok(())
}

/// 把已安装的离线数据导出为数据包（kind=data），供分发/复用到其它环境
async fn export(out_dir: Option<&Path>, data_rev: Option<&str>, arch: Option<&str>) -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    let data_dir = reg.data_dir();
    if !data_dir.is_dir() {
        bail!(
            "未找到数据目录: {}\n  请先执行 install --package/--data 或 update-data",
            data_dir.display()
        );
    }

    // 版本/架构默认值取自已安装的软件包 manifest
    let installed = fs::read_to_string(reg.root().join("manifest.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<bundle::BundleManifest>(&s).ok());
    let version = installed
        .as_ref()
        .map(|m| m.bundle_version.as_str())
        .unwrap_or("dev")
        .to_string();
    let arch_default = installed
        .as_ref()
        .map(|m| m.arch.clone())
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| match std::env::consts::ARCH {
            "x86_64" => "amd64".to_string(),
            "aarch64" => "arm64".to_string(),
            other => other.to_string(),
        });
    let arch = arch.unwrap_or(&arch_default);

    let default_rev = chrono::Local::now().format("%Y%m%d").to_string();
    let data_rev = data_rev.unwrap_or(&default_rev);

    let out = out_dir.unwrap_or_else(|| Path::new("."));
    let pkg = bundle::export_data_package(&data_dir, out, data_rev, &version, arch)?;
    let digest = fs::read_to_string(bundle::sidecar_sha256_path(&pkg))
        .ok()
        .and_then(|s| s.split_whitespace().next().map(str::to_string))
        .unwrap_or_default();
    println!("✅ 已导出数据包: {}", pkg.display());
    println!("   sha256: {digest}");
    println!(
        "   用法: nuwax-cli pkg-registry update-data --bundle {}  (或 install --data)",
        pkg.display()
    );
    Ok(())
}

/// 合并私有包 → 原子替换 data/。返回旧数据的备份路径（若有旧数据）。
/// 调用方需先停止旧服务（`stop_if_running`）。
async fn replace_data_with_staging(
    reg: &PkgRegistry,
    staged_data: &Path,
) -> Result<Option<PathBuf>> {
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

    // 按顶层子目录（verdaccio / devpi）做内容交换：**保留挂载点目录本身的 inode**，
    // 不整体 rename 替换 data/（macOS/OrbStack 文件共享层可能仍把路径解析到旧 inode，
    // 导致新容器看不到新数据）。
    let backup = reg
        .root()
        .join(format!("{}{}", consts::BACKUP_PREFIX, now_marker()));
    let had_old = data_dir.exists();
    fs::create_dir_all(&data_dir)
        .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;

    for entry in fs::read_dir(staged_data)? {
        let entry = entry?;
        let name = entry.file_name();
        let target = data_dir.join(&name);
        let backup_sub = backup.join(&name);
        bundle::swap_dir_children(&target, &entry.path(), &backup_sub)
            .with_context(|| format!("替换数据内容失败: {}", target.display()))?;
    }
    if !had_old {
        // 首次安装没有旧数据可备份，清掉 swap 建出来的空 backup 目录
        let _ = fs::remove_dir_all(&backup);
        return Ok(None);
    }
    Ok(Some(backup))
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
        let m = verify_bundle_file(b)?;
        if m.is_data() {
            println!(
                "data package: data_rev={} arch={} schema=v{} npm={} pypi={}",
                m.data_rev, m.arch, m.schema_version, m.packages.npm, m.packages.pypi
            );
        } else {
            println!(
                "registry package: version={} arch={} schema=v{} images={}",
                m.bundle_version,
                m.arch,
                m.schema_version,
                m.images.len()
            );
        }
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
    if reg.compose_path().is_file()
        && reg.env_path().is_file()
        && let Err(e) = reg.down().await
    {
        warn!("停止包私服失败（继续卸载）: {e:#}");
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
