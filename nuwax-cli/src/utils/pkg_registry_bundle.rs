//! 离线包私服 bundle 的校验 / 解包 / 完整性 / 私有包合并。
//!
//! bundle 结构（`.tar.gz`）：
//! ```text
//! manifest.json
//! images/verdaccio-6.tar
//! images/devpi-6.20.3.tar
//! src/...            # docker-packages-registry 全量（compose / config / images/devpi）
//! data/verdaccio/... # 预置缓存
//! data/devpi/...
//! ```
//! 旁路文件：`<bundle>.sha256`（必须）；`<bundle>.manifest.json`（可选，仅便于预览）。
//!
//! 设计要点（方案 §18.4）：
//! - **tar 解包保留文件 mode**：devpi 的 `.nodeinfo` 是 `0600 root`，普通 cp/rsync 会静默丢失，
//!   导致 devpi 启动失败（`contains no devpi-server data`）。
//! - **完整性校验**：devpi 必须含 `.nodeinfo` / `.serverversion` / `.sqlite` / `+files`。
//! - **私有包保护**：合并旧 data 时保留 `@nuwax/*`，不被预置包覆盖。

use anyhow::{Context, Result, bail};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

use super::contains_unsafe_component;
use super::package_replace::{set_mode, validate_archive_entry_name};

/// 当前支持的 manifest schema 版本
pub const BUNDLE_SCHEMA_VERSION: u32 = 1;

/// manifest 的 `kind` 取值：镜像仓库软件包（images + src）
pub const KIND_REGISTRY: &str = "registry";
/// manifest 的 `kind` 取值：离线数据包（data）
pub const KIND_DATA: &str = "data";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleImage {
    /// 镜像引用（如 `verdaccio/verdaccio:6`）
    pub image: String,
    /// 相对 bundle 根的 tar 路径（如 `images/verdaccio-6.tar`）
    pub tar: String,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BundlePackages {
    #[serde(default)]
    pub npm: u32,
    #[serde(default)]
    pub pypi: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleManifest {
    pub schema_version: u32,
    /// 包类型：`registry`（镜像仓库软件包：images + src）或 `data`（离线数据包：data）。
    /// 缺省时按 `images` 是否为空推断（兼容旧包）。
    #[serde(default)]
    pub kind: String,
    pub bundle_version: String,
    pub arch: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub data_rev: String,
    #[serde(default)]
    pub images: Vec<BundleImage>,
    /// devpi 镜像内 `/usr/local/bin/entrypoint.sh` 的 sha256；非空时安装时强制自检
    #[serde(default)]
    pub devpi_entrypoint_sha256: String,
    /// devpi 镜像内 `/usr/local/bin/devpi-root-reset.py` 的 sha256；非空时安装时强制自检
    #[serde(default)]
    pub devpi_root_reset_sha256: String,
    #[serde(default)]
    pub packages: BundlePackages,
}

impl BundleManifest {
    /// 是否为数据包（kind=data，或旧包缺省 kind 且 images 为空）
    pub fn is_data(&self) -> bool {
        self.kind == KIND_DATA || (self.kind.is_empty() && self.images.is_empty())
    }

    pub fn kind_label(&self) -> &'static str {
        if self.is_data() {
            KIND_DATA
        } else {
            KIND_REGISTRY
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct DataCounts {
    pub npm_packages: usize,
    pub devpi_files: usize,
    pub devpi_wheels: usize,
}

/// `<bundle>.sha256` 旁路文件路径
pub fn sidecar_sha256_path(bundle: &Path) -> PathBuf {
    PathBuf::from(format!("{}.sha256", bundle.display()))
}

/// 校验 bundle 的 sha256 旁路文件。成功返回实际哈希。
pub fn verify_sha256(bundle: &Path) -> Result<String> {
    if !bundle.is_file() {
        bail!(
            "{}",
            t!("pkg_registry.bundle.not_found", path = bundle.display())
        );
    }
    let sidecar = sidecar_sha256_path(bundle);
    if !sidecar.is_file() {
        bail!(
            "{}",
            t!(
                "pkg_registry.bundle.sha256_sidecar_missing",
                path = sidecar.display()
            )
        );
    }
    let content = fs::read_to_string(&sidecar).with_context(|| {
        t!(
            "pkg_registry.bundle.sha256_read_failed",
            path = sidecar.display()
        )
    })?;
    let expected = content
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!(
            "{}",
            t!(
                "pkg_registry.bundle.sha256_invalid",
                path = sidecar.display()
            )
        );
    }
    let actual = client_core::backup_release::file_hash(bundle).with_context(|| {
        t!(
            "pkg_registry.bundle.sha256_compute_failed",
            path = bundle.display()
        )
    })?;
    if actual != expected {
        bail!(
            "{}",
            t!(
                "pkg_registry.bundle.sha256_mismatch",
                expected = expected,
                actual = actual,
                path = bundle.display()
            )
        );
    }
    Ok(actual)
}

/// 把归档内路径规范化为相对路径；拒绝 `..` / 绝对路径 / 前缀。
fn normalize_relative(path: &Path) -> Result<PathBuf> {
    if contains_unsafe_component(path) {
        bail!("Unsafe bundle path: {}", path.display());
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(name) => out.push(name),
            _ => bail!("Unsafe bundle path component: {}", path.display()),
        }
    }
    Ok(out)
}

/// 从归档中读取 `manifest.json`（不依赖任何旁路文件）。
pub fn read_manifest_from_archive(bundle: &Path) -> Result<BundleManifest> {
    let file = File::open(bundle)
        .with_context(|| t!("pkg_registry.bundle.open_failed", path = bundle.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries()? {
        let mut entry = entry?;
        validate_archive_entry_name(&entry.path_bytes())?;
        let path = entry.path()?.into_owned();
        let rel = normalize_relative(&path)?;
        if rel.as_os_str() == "manifest.json" {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            let manifest: BundleManifest = serde_json::from_slice(&buf)
                .context(t!("pkg_registry.bundle.manifest_parse_failed"))?;
            if manifest.schema_version != BUNDLE_SCHEMA_VERSION {
                bail!(
                    "{}",
                    t!(
                        "pkg_registry.bundle.unsupported_schema",
                        found = manifest.schema_version,
                        supported = BUNDLE_SCHEMA_VERSION
                    )
                );
            }
            return Ok(manifest);
        }
    }
    bail!(
        "{}",
        t!(
            "pkg_registry.bundle.manifest_missing",
            path = bundle.display()
        )
    )
}

/// 解包 bundle 到目标目录（**保留文件 mode**；拒绝链接/特殊文件）。
pub fn extract_bundle(bundle: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest).with_context(|| {
        t!(
            "pkg_registry.bundle.create_staging_failed",
            path = dest.display()
        )
    })?;
    let file = File::open(bundle)
        .with_context(|| t!("pkg_registry.bundle.open_failed", path = bundle.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    let mut file_count = 0usize;
    for entry in archive.entries()? {
        let mut entry = entry?;
        validate_archive_entry_name(&entry.path_bytes())?;
        let path = entry.path()?.into_owned();
        let rel = normalize_relative(&path)?;
        if rel.as_os_str().is_empty() {
            continue;
        }
        let kind = entry.header().entry_type();
        if kind.is_symlink() || kind.is_hard_link() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.bundle.link_not_allowed",
                    path = path.display()
                )
            );
        }
        let out_path = dest.join(&rel);
        if kind.is_dir() {
            fs::create_dir_all(&out_path)?;
            continue;
        }
        if !kind.is_file() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.bundle.special_file_not_allowed",
                    path = path.display()
                )
            );
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mode = entry.header().mode().unwrap_or(0o644);
        let mut out = File::create(&out_path).with_context(|| {
            t!(
                "pkg_registry.bundle.create_file_failed",
                path = out_path.display()
            )
        })?;
        std::io::copy(&mut entry, &mut out)?;
        drop(out);
        set_mode(&out_path, mode)?;
        file_count += 1;
    }
    info!(
        "{}",
        t!(
            "pkg_registry.bundle.extract_done",
            count = file_count,
            path = dest.display()
        )
    );
    Ok(())
}

/// 校验数据目录完整性（devpi 必需文件 + verdaccio data 目录）。
pub fn check_data_integrity(data_dir: &Path) -> Result<DataCounts> {
    let devpi = data_dir.join("devpi");
    for name in [".nodeinfo", ".serverversion", ".sqlite"] {
        let p = devpi.join(name);
        if !p.is_file() {
            bail!(
                "{}",
                t!("pkg_registry.bundle.devpi_missing_file", path = p.display())
            );
        }
    }
    // devpi 的 +files 目录由服务端在首次缓存文件时才创建；刚初始化尚未下载过包时
    // 缺失属于合法空缓存状态，按 0 个文件处理，不应误报数据不完整。
    let files_dir = devpi.join("+files");
    if files_dir.exists() && !files_dir.is_dir() {
        bail!(
            "{}",
            t!(
                "pkg_registry.bundle.devpi_plusfiles_not_dir",
                path = files_dir.display()
            )
        );
    }
    let verd = data_dir.join("verdaccio").join("data");
    if !verd.is_dir() {
        bail!(
            "{}",
            t!(
                "pkg_registry.bundle.verdaccio_missing_dir",
                path = verd.display()
            )
        );
    }

    let mut counts = DataCounts {
        npm_packages: count_npm_packages(&verd)?,
        ..Default::default()
    };
    if files_dir.is_dir() {
        counts.devpi_files = count_files(&files_dir)?;
        counts.devpi_wheels = count_npm_packages_like_wheels(&files_dir);
    }
    Ok(counts)
}

fn count_files(dir: &Path) -> Result<usize> {
    let mut n = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_dir() {
                stack.push(entry.path());
            } else if ty.is_file() {
                n += 1;
            }
        }
    }
    Ok(n)
}

/// devpi `+files/` 里以 `.whl` 结尾的文件数（仅用于提示，非强校验）
fn count_npm_packages_like_wheels(dir: &Path) -> usize {
    let mut n = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "whl") {
                n += 1;
            }
        }
    }
    n
}

/// 统计 verdaccio `data/` 下已缓存的包数（含 `@scope/pkg` 两层结构）
fn count_npm_packages(data: &Path) -> Result<usize> {
    let mut n = 0usize;
    for entry in fs::read_dir(data)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if name.starts_with('@') {
            for sub in fs::read_dir(&path)? {
                let sub = sub?;
                if sub.file_type()?.is_dir() {
                    n += 1;
                }
            }
        } else {
            n += 1;
        }
    }
    Ok(n)
}

/// 用 `staged` 的子项替换 `target` 的子项：target 原内容先移入 `backup`。
///
/// **不替换 `target` 目录本身（保留其 inode）**——该目录通常是 bind mount 的源目录
/// （`data/verdaccio` / `data/devpi`）。如果整体 rename 替换目录，
/// macOS/OrbStack 的文件共享层可能短时间内仍把路径解析到旧 inode，
/// 导致新容器看不到新数据（表现为包里还是旧缓存）。
pub fn swap_dir_children(target: &Path, staged: &Path, backup: &Path) -> Result<()> {
    fs::create_dir_all(target).with_context(|| {
        t!(
            "pkg_registry.bundle.create_target_failed",
            path = target.display()
        )
    })?;
    fs::create_dir_all(backup).with_context(|| {
        t!(
            "pkg_registry.bundle.create_backup_failed",
            path = backup.display()
        )
    })?;

    // 1. 旧子项 → backup
    for entry in fs::read_dir(target)? {
        let entry = entry?;
        fs::rename(entry.path(), backup.join(entry.file_name())).with_context(|| {
            t!(
                "pkg_registry.bundle.backup_item_failed",
                path = entry.path().display()
            )
        })?;
    }
    // 2. staged 子项 → target
    if staged.is_dir() {
        for entry in fs::read_dir(staged)? {
            let entry = entry?;
            fs::rename(entry.path(), target.join(entry.file_name())).with_context(|| {
                t!(
                    "pkg_registry.bundle.write_item_failed",
                    path = entry.path().display()
                )
            })?;
        }
    }
    Ok(())
}

/// 从 `backup` 恢复 `target` 的子项（清空 target 当前子项后放回；用于回滚）。
pub fn restore_dir_children(target: &Path, backup: &Path) -> Result<()> {
    if target.is_dir() {
        for entry in fs::read_dir(target)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
        }
    } else {
        fs::create_dir_all(target).with_context(|| {
            t!(
                "pkg_registry.bundle.create_target_failed",
                path = target.display()
            )
        })?;
    }
    if backup.is_dir() {
        for entry in fs::read_dir(backup)? {
            let entry = entry?;
            fs::rename(entry.path(), target.join(entry.file_name())).with_context(|| {
                t!(
                    "pkg_registry.bundle.restore_item_failed",
                    path = entry.path().display()
                )
            })?;
        }
    }
    Ok(())
}

/// 权限预检用的探测文件名前缀。带进程号，避免与残留的探测文件混淆。
const WRITE_PROBE_PREFIX: &str = ".pkg-registry-probe-";
/// 权限不足时最多列出的目录个数（够用户定位问题即可）。
const MAX_DENIED_REPORT: usize = 8;

/// 目录对当前进程是否可写：在其中创建并立即删除一个探测文件。
///
/// 按进程的真实身份判断（root 恒为可写），ACL 等 mode 位看不出来的限制也能覆盖到。
fn probe_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!("{WRITE_PROBE_PREFIX}{}", std::process::id()));
    for attempt in 0..2 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(_) => {
                let _ = fs::remove_file(&probe);
                return true;
            }
            // 同名残留（上次运行异常退出留下的）：清掉后再试一次
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt == 0 => {
                let _ = fs::remove_file(&probe);
            }
            Err(_) => return false,
        }
    }
    false
}

/// 递归收集不可写的目录。`depth` 是还要向下检查的层数：
/// 父目录不可写时里面的内容本来就无法移动或删除，不再深入。
fn collect_unwritable_dirs(dir: &Path, depth: usize, denied: &mut Vec<PathBuf>) {
    if denied.len() >= MAX_DENIED_REPORT {
        return;
    }
    if !probe_dir_writable(dir) {
        denied.push(dir.to_path_buf());
        return;
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // 符号链接不是我们要移动/删除的目录本身，跳过
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        collect_unwritable_dirs(&entry.path(), depth - 1, denied);
        if denied.len() >= MAX_DENIED_REPORT {
            return;
        }
    }
}

fn permission_denied_error(action: &str, denied: &[PathBuf]) -> anyhow::Error {
    let mut msg = t!(
        "pkg_registry.bundle.permission_denied_head",
        action = action
    )
    .to_string();
    for p in denied {
        msg.push_str(&format!("  {}\n", p.display()));
    }
    if denied.len() >= MAX_DENIED_REPORT {
        msg.push_str(&t!("pkg_registry.bundle.permission_denied_more"));
    }
    msg.push_str(&t!("pkg_registry.bundle.permission_denied_hint"));
    anyhow::anyhow!(msg)
}

/// 替换数据之前的权限预检（`update-data`、带数据包的 `install --force`）。
///
/// 替换要把 `data/<子目录>` 的子项移进备份目录、再把新数据移进来。移动目录到另一个父目录时，
/// 目录本身也必须可写（内核要更新它的 `..`），而 `data/devpi/+files` 这类目录常常是容器以
/// root 创建的。所以检查范围是 `data`、它的一层子目录和两层子目录。必须在**停止服务之前**调用：
/// 否则普通用户会在私服停掉之后才失败，留下「服务已停、数据没换成」的半成品状态。
pub fn ensure_data_replaceable(data_dir: &Path) -> Result<()> {
    if !data_dir.is_dir() {
        return Ok(());
    }
    let mut denied = Vec::new();
    collect_unwritable_dirs(data_dir, 2, &mut denied);
    if denied.is_empty() {
        Ok(())
    } else {
        Err(permission_denied_error(
            &t!("pkg_registry.bundle.action_replace"),
            &denied,
        ))
    }
}

/// 删除整个数据目录之前的权限预检（`uninstall --purge-data`）：逐层删除子项需要其中每个目录都可写。
pub fn ensure_tree_removable(root: &Path) -> Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let mut denied = Vec::new();
    collect_unwritable_dirs(root, usize::MAX, &mut denied);
    if denied.is_empty() {
        Ok(())
    } else {
        Err(permission_denied_error(
            &t!("pkg_registry.bundle.action_remove"),
            &denied,
        ))
    }
}

/// 递归复制目录（保留文件权限 —— `fs::copy` 在 unix 上会复制 mode）。
pub fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| {
        t!(
            "pkg_registry.bundle.create_dir_failed",
            path = dst.display()
        )
    })?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            fs::copy(&from, &to).with_context(|| {
                t!(
                    "pkg_registry.bundle.copy_failed",
                    from = from.display(),
                    to = to.display()
                )
            })?;
        } else if ty.is_symlink() {
            warn!(
                "{}",
                t!("pkg_registry.bundle.skip_symlink", path = from.display())
            );
        }
    }
    Ok(())
}

/// 合并旧数据里的客户私有 npm 包（`@nuwax/*`）到新的 staging 数据。
/// 仅补回新数据里缺失的包，不覆盖预置数据。
pub fn merge_private_packages(
    old_data: &Path,
    new_data: &Path,
    scope: &str,
) -> Result<Vec<String>> {
    let src_scope = old_data.join("verdaccio").join("data").join(scope);
    if !src_scope.is_dir() {
        return Ok(Vec::new());
    }
    let dst_scope = new_data.join("verdaccio").join("data").join(scope);
    fs::create_dir_all(&dst_scope)?;
    let mut restored = Vec::new();
    for entry in fs::read_dir(&src_scope)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let dst = dst_scope.join(&name);
        if dst.exists() {
            continue;
        }
        copy_dir_recursive(&path, &dst)?;
        restored.push(name.to_string_lossy().to_string());
    }
    Ok(restored)
}

/// 把 bundle 的 `src/` 树写入安装根目录（跳过 `data/`）。
/// 保留客户已修改的文件：`.env.offline`（端口/密码）与 `config/verdaccio/htpasswd`（发布账号）。
pub fn copy_src_tree(src: &Path, root: &Path) -> Result<Vec<String>> {
    if !src.is_dir() {
        bail!("{}", t!("pkg_registry.bundle.src_missing"));
    }
    let mut written = Vec::new();
    copy_src_entries(src, root, &mut written, "")?;
    Ok(written)
}

fn copy_src_entries(
    src: &Path,
    dst: &Path,
    written: &mut Vec<String>,
    rel_prefix: &str,
) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            // 数据目录由专门的 data/ 流程管理，不从 src 拷贝
            if name == "data" {
                continue;
            }
            fs::create_dir_all(&to)?;
            copy_src_entries(&from, &to, written, &rel)?;
        } else if ty.is_file() {
            // 保留客户已改过的离线配置（端口/密码）与私有包发布账号
            if (rel == ".env.offline" || rel == "config/verdaccio/htpasswd") && to.exists() {
                warn!(
                    "{}",
                    t!(
                        "pkg_registry.bundle.keep_existing_config",
                        path = to.display()
                    )
                );
                continue;
            }
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&from, &to).with_context(|| {
                t!(
                    "pkg_registry.bundle.write_failed",
                    from = from.display(),
                    to = to.display()
                )
            })?;
            written.push(to.display().to_string());
        }
    }
    Ok(())
}

/// 从已安装的 `data/` 导出「离线数据包」（`manifest.json` + `data/`），
/// 并在输出目录写出 `<pkg>.sha256` 与 `<base>.manifest.json` 旁路文件。
///
/// 产物与打包脚本 `--data-only` 的格式一致（`packages-registry-data-<rev>-<arch>.tar.gz`），
/// 可直接用于 `install --data` / `update-data`。
///
/// 注意：tar 打包保留文件 mode；若数据由容器以 root 写出（如 devpi 的 `.nodeinfo` 0600），
/// 需要以 root / sudo 运行才能读取。
pub fn export_data_package(
    data_dir: &Path,
    out_dir: &Path,
    data_rev: &str,
    bundle_version: &str,
    arch: &str,
) -> Result<PathBuf> {
    if !data_dir.is_dir() {
        bail!(
            "{}",
            t!(
                "pkg_registry.bundle.data_dir_missing",
                path = data_dir.display()
            )
        );
    }
    let counts = check_data_integrity(data_dir)?;

    fs::create_dir_all(out_dir).with_context(|| {
        t!(
            "pkg_registry.bundle.create_out_dir_failed",
            path = out_dir.display()
        )
    })?;

    let manifest = BundleManifest {
        schema_version: BUNDLE_SCHEMA_VERSION,
        kind: KIND_DATA.to_string(),
        bundle_version: bundle_version.to_string(),
        arch: arch.to_string(),
        created_at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        data_rev: data_rev.to_string(),
        images: Vec::new(),
        devpi_entrypoint_sha256: String::new(),
        devpi_root_reset_sha256: String::new(),
        packages: BundlePackages {
            npm: counts.npm_packages as u32,
            pypi: counts.devpi_files as u32,
        },
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .context(t!("pkg_registry.bundle.serialize_manifest_failed"))?;

    let base = format!("packages-registry-data-{data_rev}-{arch}");
    let pkg_path = out_dir.join(format!("{base}.tar.gz"));
    let tmp = out_dir.join(format!(".{base}.tar.gz.tmp"));

    {
        let file = File::create(&tmp).with_context(|| {
            t!(
                "pkg_registry.bundle.create_tmp_pkg_failed",
                path = tmp.display()
            )
        })?;
        let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(enc);

        // manifest.json（放在包根）
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
        header.set_cksum();
        builder
            .append_data(&mut header, "manifest.json", manifest_bytes.as_slice())
            .context(t!("pkg_registry.bundle.write_manifest_failed"))?;

        // data/（append_dir_all 保留每个文件的 mode）
        builder.append_dir_all("data", data_dir).with_context(|| {
            t!(
                "pkg_registry.bundle.pack_data_failed",
                path = data_dir.display()
            )
        })?;
        builder
            .into_inner()
            .context(t!("pkg_registry.bundle.write_tar_failed"))?
            .finish()
            .context(t!("pkg_registry.bundle.finish_gzip_failed"))?;
    }
    fs::rename(&tmp, &pkg_path).context(t!("pkg_registry.bundle.write_pkg_failed"))?;

    let digest = client_core::backup_release::file_hash(&pkg_path)?;
    fs::write(
        sidecar_sha256_path(&pkg_path),
        format!(
            "{digest}  {}\n",
            pkg_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
    )?;
    fs::write(
        out_dir.join(format!("{base}.manifest.json")),
        &manifest_bytes,
    )?;
    Ok(pkg_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 构造一个最小合法的 devpi/verdaccio 数据目录
    fn make_data(root: &Path) {
        let devpi = root.join("devpi");
        fs::create_dir_all(devpi.join("+files")).unwrap();
        for name in [".nodeinfo", ".serverversion", ".sqlite"] {
            fs::write(devpi.join(name), b"x").unwrap();
        }
        let verd = root.join("verdaccio").join("data");
        fs::create_dir_all(verd.join("is-odd")).unwrap();
        fs::write(verd.join("is-odd").join("package.json"), b"{}").unwrap();
        fs::create_dir_all(verd.join("@nuwax")).unwrap();
    }

    #[test]
    fn integrity_ok_and_counts() {
        let tmp = std::env::temp_dir().join("prego-int-ok");
        let _ = fs::remove_dir_all(&tmp);
        make_data(&tmp);
        let counts = check_data_integrity(&tmp).unwrap();
        assert_eq!(counts.npm_packages, 1);
        assert_eq!(counts.devpi_files, 0);
    }

    #[test]
    fn integrity_allows_missing_devpi_plus_files() {
        let tmp = std::env::temp_dir().join("prego-int-no-plusfiles");
        let _ = fs::remove_dir_all(&tmp);
        make_data(&tmp);
        fs::remove_dir_all(tmp.join("devpi").join("+files")).unwrap();
        let counts = check_data_integrity(&tmp).unwrap();
        assert_eq!(counts.devpi_files, 0);
        assert_eq!(counts.devpi_wheels, 0);
    }

    #[test]
    fn integrity_rejects_missing_nodeinfo() {
        let tmp = std::env::temp_dir().join("prego-int-missing");
        let _ = fs::remove_dir_all(&tmp);
        make_data(&tmp);
        fs::remove_file(tmp.join("devpi").join(".nodeinfo")).unwrap();
        let err = check_data_integrity(&tmp).unwrap_err().to_string();
        assert!(err.contains(".nodeinfo"), "unexpected: {err}");
    }

    #[test]
    fn merge_private_packages_restores_only_missing() {
        let old = std::env::temp_dir().join("prego-merge-old");
        let new = std::env::temp_dir().join("prego-merge-new");
        let _ = fs::remove_dir_all(&old);
        let _ = fs::remove_dir_all(&new);
        make_data(&old);
        make_data(&new);
        // old 里放一个客户私有包
        let pkg = old
            .join("verdaccio")
            .join("data")
            .join("@nuwax")
            .join("verify-pkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(
            pkg.join("package.json"),
            b"{\"name\":\"@nuwax/verify-pkg\"}",
        )
        .unwrap();
        let restored = merge_private_packages(&old, &new, "@nuwax").unwrap();
        assert_eq!(restored, vec!["verify-pkg".to_string()]);
        assert!(
            new.join("verdaccio")
                .join("data")
                .join("@nuwax")
                .join("verify-pkg")
                .exists()
        );
    }

    /// 用 tar 打包再解包，确认文件 mode 被保留（.nodeinfo 0600）
    #[test]
    fn extract_preserves_file_mode() {
        let dir = std::env::temp_dir().join("prego-tar-mode");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a")).unwrap();
        let secret = dir.join("a").join(".nodeinfo");
        fs::write(&secret, b"secret").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        }

        let bundle_path = dir.join("b.tar.gz");
        {
            let f = File::create(&bundle_path).unwrap();
            let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            builder.append_dir_all("a", dir.join("a")).unwrap();
            builder.finish().unwrap();
        }

        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        extract_bundle(&bundle_path, &out).unwrap();
        let extracted = out.join("a").join(".nodeinfo");
        assert!(extracted.is_file());
        assert_eq!(fs::read(&extracted).unwrap(), b"secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&extracted).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "mode not preserved: {mode:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn extract_rejects_parent_dir_entry() {
        // 手工构造一个含 ../ 的 tar.gz
        let dir = std::env::temp_dir().join("prego-tar-evil");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let bundle_path = dir.join("evil.tar.gz");
        {
            let f = File::create(&bundle_path).unwrap();
            let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            let mut builder = tar::Builder::new(enc);
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            header.set_cksum();
            // tar crate 的 set_path 会规范化；用 set_path 写 ../x 可能被拒，所以直接写字节名
            let data = b"x";
            let mut h = header;
            {
                let bytes = h.as_old_mut().name.as_mut();
                bytes[..6].copy_from_slice(b"../x\0\0");
            }
            // 需要重算校验和
            h.set_cksum();
            builder.append(&h, &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let out = dir.join("out");
        fs::create_dir_all(&out).unwrap();
        let r = extract_bundle(&bundle_path, &out);
        assert!(r.is_err(), "expected unsafe path rejection");
    }

    #[test]
    fn sha256_sidecar_roundtrip() {
        let dir = std::env::temp_dir().join("prego-sha");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.tar.gz");
        {
            let mut fh = File::create(&f).unwrap();
            fh.write_all(b"hello").unwrap();
        }
        let hash = client_core::backup_release::file_hash(&f).unwrap();
        fs::write(sidecar_sha256_path(&f), format!("{hash}  x.tar.gz\n")).unwrap();
        let actual = verify_sha256(&f).unwrap();
        assert_eq!(actual, hash);
        // 篡改后必须报错
        fs::write(&f, b"tampered").unwrap();
        assert!(verify_sha256(&f).is_err());
    }

    /// swap_dir_children 必须保留 target 目录 inode（bind mount 安全）并交换子项
    #[test]
    fn swap_dir_children_keeps_target_inode() {
        let base = std::env::temp_dir().join("prego-swap");
        let _ = fs::remove_dir_all(&base);
        let target = base.join("target");
        let staged = base.join("staged");
        let backup = base.join("backup");
        fs::create_dir_all(target.join("old-sub")).unwrap();
        fs::write(target.join("old.txt"), b"old").unwrap();
        fs::create_dir_all(staged.join("new-sub")).unwrap();
        fs::write(staged.join("new.txt"), b"new").unwrap();

        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(&target).unwrap().ino()
        };

        swap_dir_children(&target, &staged, &backup).unwrap();

        // 新内容就位、旧内容进 backup
        assert!(target.join("new.txt").is_file());
        assert!(target.join("new-sub").is_dir());
        assert!(!target.join("old.txt").exists());
        assert!(backup.join("old.txt").is_file());
        assert!(backup.join("old-sub").is_dir());
        assert_eq!(fs::read(target.join("new.txt")).unwrap(), b"new");

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ino_after = fs::metadata(&target).unwrap().ino();
            assert_eq!(ino_before, ino_after, "target dir inode must not change");
        }

        // 回滚：恢复旧内容
        restore_dir_children(&target, &backup).unwrap();
        assert!(target.join("old.txt").is_file());
        assert!(target.join("old-sub").is_dir());
        assert!(!target.join("new.txt").exists());
        assert_eq!(fs::read(target.join("old.txt")).unwrap(), b"old");
    }

    /// swap 在 target 不存在/为空时也要能工作（首次安装）
    #[test]
    fn swap_dir_children_handles_missing_target() {
        let base = std::env::temp_dir().join("prego-swap-new");
        let _ = fs::remove_dir_all(&base);
        let target = base.join("target");
        let staged = base.join("staged");
        let backup = base.join("backup");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("a.txt"), b"a").unwrap();

        swap_dir_children(&target, &staged, &backup).unwrap();
        assert!(target.join("a.txt").is_file());
        assert_eq!(fs::read(target.join("a.txt")).unwrap(), b"a");
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// 当前进程是否能无视目录权限（root 等）：此时「不可写」的用例无法构造，跳过
    #[cfg(unix)]
    fn can_bypass_dir_permissions() -> bool {
        let dir = std::env::temp_dir().join(format!("prego-bypass-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        set_mode(&dir, 0o555);
        let bypass = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join("p"))
            .is_ok();
        set_mode(&dir, 0o755);
        let _ = fs::remove_dir_all(&dir);
        bypass
    }

    fn probe_files_left(dir: &Path) -> usize {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with(".pkg-registry-probe-")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    /// 所有目录都归当前用户时预检通过，且不留任何探测文件
    #[test]
    fn prechecks_pass_when_all_dirs_writable() {
        let tmp = std::env::temp_dir().join("prego-precheck-ok");
        let _ = fs::remove_dir_all(&tmp);
        make_data(&tmp);
        ensure_data_replaceable(&tmp).unwrap();
        ensure_tree_removable(&tmp).unwrap();
        assert_eq!(probe_files_left(&tmp), 0);
        assert_eq!(probe_files_left(&tmp.join("devpi")), 0);
        assert_eq!(probe_files_left(&tmp.join("devpi").join("+files")), 0);
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 数据目录还不存在（首次安装）时预检直接通过
    #[test]
    fn prechecks_pass_when_dir_missing() {
        let tmp = std::env::temp_dir().join("prego-precheck-missing");
        let _ = fs::remove_dir_all(&tmp);
        ensure_data_replaceable(&tmp).unwrap();
        ensure_tree_removable(&tmp).unwrap();
    }

    /// devpi 的 +files 由容器以 root 创建（这里用只读目录模拟）：替换数据之前就应报错并提示
    /// 改用 sudo，而不是等私服停掉之后才失败
    #[test]
    #[cfg(unix)]
    fn replaceable_reports_unwritable_child_dir_with_sudo_hint() {
        if can_bypass_dir_permissions() {
            return;
        }
        let tmp = std::env::temp_dir().join("prego-precheck-denied");
        let _ = fs::remove_dir_all(&tmp);
        make_data(&tmp);
        let plus_files = tmp.join("devpi").join("+files");
        set_mode(&plus_files, 0o555);
        let err = ensure_data_replaceable(&tmp).unwrap_err().to_string();
        set_mode(&plus_files, 0o755);
        assert!(err.contains("+files"), "应指出不可写的目录: {err}");
        assert!(err.contains("sudo"), "应提示改用 sudo: {err}");
        assert!(
            err.contains("was not stopped"),
            "should state that the check ran before stopping: {err}"
        );
        assert_eq!(probe_files_left(&plus_files), 0);
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 替换数据只移动 data/<子目录> 的直接子项，更深的只读目录不算问题；
    /// 删除整棵树则要求每一层都可写
    #[test]
    #[cfg(unix)]
    fn removable_checks_whole_tree_while_replaceable_checks_two_levels() {
        if can_bypass_dir_permissions() {
            return;
        }
        let tmp = std::env::temp_dir().join("prego-precheck-deep");
        let _ = fs::remove_dir_all(&tmp);
        make_data(&tmp);
        let deep = tmp.join("verdaccio").join("data").join("is-odd");
        set_mode(&deep, 0o555);
        ensure_data_replaceable(&tmp).unwrap();
        let err = ensure_tree_removable(&tmp).unwrap_err().to_string();
        set_mode(&deep, 0o755);
        assert!(err.contains("is-odd"), "应指出深层不可写的目录: {err}");
        assert!(err.contains("sudo"), "应提示改用 sudo: {err}");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn export_data_package_roundtrip() {
        let base = std::env::temp_dir().join("prego-export");
        let _ = fs::remove_dir_all(&base);
        let data = base.join("data");
        let out = base.join("out");
        make_data(&data);

        let pkg = export_data_package(&data, &out, "rev1", "0.1.511", "amd64").unwrap();
        assert!(pkg.is_file());
        assert_eq!(
            pkg.file_name().unwrap().to_string_lossy(),
            "packages-registry-data-rev1-amd64.tar.gz"
        );
        // sha256 sidecar 与外部 manifest 存在且可校验
        verify_sha256(&pkg).unwrap();
        assert!(
            out.join("packages-registry-data-rev1-amd64.manifest.json")
                .is_file()
        );
        // 包里 manifest 可读，kind=data、计数正确
        let m = read_manifest_from_archive(&pkg).unwrap();
        assert!(m.is_data());
        assert_eq!(m.data_rev, "rev1");
        assert_eq!(m.packages.npm, 1);
        // 解包后数据完整性校验通过
        let dest = base.join("extract");
        fs::create_dir_all(&dest).unwrap();
        extract_bundle(&pkg, &dest).unwrap();
        let counts = check_data_integrity(&dest.join("data")).unwrap();
        assert_eq!(counts.npm_packages, 1);
    }

    #[test]
    fn copy_src_tree_preserves_env_and_htpasswd() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-copy-src-{}", uuid::Uuid::new_v4()));
        let src = tmp.join("src");
        let root = tmp.join("root");
        fs::create_dir_all(src.join("config/verdaccio")).unwrap();
        fs::write(src.join(".env.offline.example"), b"NEW_EXAMPLE").unwrap();
        fs::write(src.join("docker-compose.offline.yml"), b"NEW_COMPOSE").unwrap();
        fs::write(src.join("config/verdaccio/htpasswd"), b"new:hash").unwrap();
        fs::write(src.join("config/verdaccio/config-offline.yaml"), b"NEW_CFG").unwrap();
        fs::create_dir_all(src.join("overrides/registry-entry")).unwrap();
        fs::write(
            src.join("overrides/registry-entry/registry.override.json.example"),
            b"EXAMPLE",
        )
        .unwrap();

        fs::create_dir_all(root.join("config/verdaccio")).unwrap();
        fs::write(root.join(".env.offline"), b"OLD_ENV").unwrap();
        fs::write(root.join("config/verdaccio/htpasswd"), b"old:hash").unwrap();
        fs::write(
            root.join("config/verdaccio/config-offline.yaml"),
            b"OLD_CFG",
        )
        .unwrap();
        fs::create_dir_all(root.join("overrides/registry-entry")).unwrap();
        fs::write(
            root.join("overrides/registry-entry/registry.override.json"),
            b"USER_OVERRIDE",
        )
        .unwrap();

        copy_src_tree(&src, &root).unwrap();
        // 客户配置保留
        assert_eq!(fs::read(root.join(".env.offline")).unwrap(), b"OLD_ENV");
        assert_eq!(
            fs::read(root.join("config/verdaccio/htpasswd")).unwrap(),
            b"old:hash"
        );
        // 其余文件更新
        assert_eq!(
            fs::read(root.join("docker-compose.offline.yml")).unwrap(),
            b"NEW_COMPOSE"
        );
        assert_eq!(
            fs::read(root.join("config/verdaccio/config-offline.yaml")).unwrap(),
            b"NEW_CFG"
        );
        // 用户元数据覆盖文件不在软件包 src 中，升级时保留；示例文件随包更新
        assert_eq!(
            fs::read(root.join("overrides/registry-entry/registry.override.json")).unwrap(),
            b"USER_OVERRIDE"
        );
        assert_eq!(
            fs::read(root.join("overrides/registry-entry/registry.override.json.example")).unwrap(),
            b"EXAMPLE"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod i18n_tests {
    use rust_i18n::t;

    /// pkg-registry 模块用到的每个文案 key 在三种语言里都必须有文案。
    /// 缺文案时 `t!` 会把 key 原样返回，用户就会在终端里看到 "pkg_registry.xxx"——编译期发现不了。
    #[test]
    fn every_pkg_registry_key_has_text_in_all_locales() {
        let sources = [
            include_str!("../commands/pkg_registry.rs"),
            include_str!("../commands/pkg_registry_env.rs"),
            include_str!("../docker_service/pkg_registry.rs"),
            include_str!("pkg_registry_bundle.rs"),
        ];
        let mut keys = Vec::new();
        for src in sources {
            // 只看正式代码；测试代码里也有 "pkg_registry.…" 字样
            let code = src.split("\n#[cfg(test)]\n").next().unwrap_or("");
            for part in code.split("\"pkg_registry.").skip(1) {
                let end = part.find('"').unwrap_or(0);
                keys.push(format!("pkg_registry.{}", &part[..end]));
            }
        }
        keys.sort();
        keys.dedup();
        assert!(keys.len() > 200, "unexpectedly few keys: {}", keys.len());
        let mut missing = Vec::new();
        for key in &keys {
            for locale in ["en", "zh-CN", "zh-TW"] {
                let text = t!(key.as_str(), locale = locale);
                if text.is_empty() || text == key.as_str() {
                    missing.push(format!("{key} [{locale}]"));
                }
            }
        }
        assert!(missing.is_empty(), "missing translations: {missing:#?}");
    }
}
