//! 离线包私服（npm/PyPI）的 compose 项目操作封装。
//!
//! 私服是**独立 compose 项目**（project name = `packages-registry`），
//! 与主平台 `docker` 项目的启停完全解耦。

use anyhow::{Context, Result, bail};
use client_core::constants::pkg_registry as consts;
use client_core::container::{DockerManager, ServiceInfo};
use rust_i18n::t;
use std::path::{Path, PathBuf};
use tracing::info;

/// Python 解释器镜像服务（软件包 ≥ 0.1.541 的 compose 才有；复用 Pingap 的 directory 插件做静态文件服务，
/// 客户端用 `UV_PYTHON_INSTALL_MIRROR=http://<私服>:<端口>` 让 uv 从这里下载 Python）
const PYTHON_MIRROR_SERVICE: &str = "python-mirror";
/// 与软件包 compose 的默认端口一致（`${PYTHON_MIRROR_PORT:-3142}`）
const PYTHON_MIRROR_DEFAULT_PORT: u16 = 3142;
/// 统一入口 + 元数据服务（软件包 ≥ 0.1.542 的 compose 才有；客户端只填一个 base 地址）
const REGISTRY_ENTRY_SERVICE: &str = "registry-entry";
/// 统一入口元数据生成/校验一次性服务（软件包 ≥ 0.1.542 的 compose 才有）
const REGISTRY_METADATA_SERVICE: &str = "registry-metadata";
/// 与软件包 compose 的默认端口一致（`${REGISTRY_ENTRY_PORT:-31820}`）
const REGISTRY_ENTRY_DEFAULT_PORT: u16 = 31820;

/// 私服 compose 项目句柄
pub struct PkgRegistry {
    root: PathBuf,
    manager: DockerManager,
}

impl PkgRegistry {
    /// 使用默认安装根（相对当前工作目录 `./docker-packages-registry`）
    pub fn new() -> Result<Self> {
        Self::at(consts::get_dir_path())
    }

    /// 在指定根目录构造。`compose_file` / `env_file` 由根目录推导。
    pub fn at(root: PathBuf) -> Result<Self> {
        let compose = root.join(consts::COMPOSE_FILE_NAME);
        let env = root.join(consts::ENV_FILE_NAME);
        let manager =
            DockerManager::with_project(compose, env, Some(consts::PROJECT_NAME.to_string()))
                .context(t!("pkg_registry.compose.init_manager_failed"))?;
        Ok(Self { root, manager })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn compose_path(&self) -> PathBuf {
        self.root.join(consts::COMPOSE_FILE_NAME)
    }

    pub fn env_path(&self) -> PathBuf {
        self.root.join(consts::ENV_FILE_NAME)
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join(consts::DATA_DIR_NAME)
    }

    /// 读取 .env.offline 中的键（不存在/缺失返回 None）
    fn env_value(&self, key: &str) -> Option<String> {
        let content = std::fs::read_to_string(self.env_path()).ok()?;
        content.lines().find_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
        })
    }

    /// 是否启用了 Pingap HTTPS 入口（REGISTRY_INGRESS=pingap）
    pub fn ingress_enabled(&self) -> bool {
        self.env_value("REGISTRY_INGRESS").as_deref() == Some("pingap")
    }

    /// compose 文件里是否定义了某个顶层服务（服务名在文件里缩进两个空格：`  python-mirror:`）。
    /// 用来判断已安装软件包的能力：老软件包的 compose 没有新服务，不能把它加进启动列表。
    fn compose_has_service(compose: &str, name: &str) -> bool {
        compose.lines().any(|line| {
            line.strip_prefix("  ")
                .is_some_and(|rest| rest.starts_with(&format!("{name}:")))
        })
    }

    /// 是否启用 Python 解释器镜像服务（uv `python install` 的静态文件服务）：
    /// 软件包 ≥ 0.1.541 的 compose 才有 `python-mirror` 服务，且 `.env.offline` 没有用
    /// `REGISTRY_PYTHON_MIRROR_ENABLED=false|0|no|off` 显式关闭。
    fn python_mirror_enabled_in(compose: &str, flag: Option<&str>) -> bool {
        if !Self::compose_has_service(compose, PYTHON_MIRROR_SERVICE) {
            return false;
        }
        let disabled = ["false", "0", "no", "off"];
        !flag.is_some_and(|v| disabled.contains(&v.trim().to_ascii_lowercase().as_str()))
    }

    pub fn python_mirror_enabled(&self) -> bool {
        let compose = std::fs::read_to_string(self.compose_path()).unwrap_or_default();
        Self::python_mirror_enabled_in(
            &compose,
            self.env_value("REGISTRY_PYTHON_MIRROR_ENABLED").as_deref(),
        )
    }

    /// Python 解释器镜像对外端口（`.env.offline` 的 `PYTHON_MIRROR_PORT`，默认与 compose 一致：3142）
    pub fn python_mirror_port(&self) -> u16 {
        self.env_value("PYTHON_MIRROR_PORT")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(PYTHON_MIRROR_DEFAULT_PORT)
    }

    /// 是否启用统一入口 + 元数据服务：软件包 ≥ 0.1.542 的 compose 才有 `registry-entry`，
    /// 且 `.env.offline` 没有用 `REGISTRY_ENTRY_ENABLED=false|0|no|off` 显式关闭。
    fn registry_entry_enabled_in(compose: &str, flag: Option<&str>) -> bool {
        if !Self::compose_has_service(compose, REGISTRY_ENTRY_SERVICE) {
            return false;
        }
        let disabled = ["false", "0", "no", "off"];
        !flag.is_some_and(|v| disabled.contains(&v.trim().to_ascii_lowercase().as_str()))
    }

    pub fn registry_entry_enabled(&self) -> bool {
        let compose = std::fs::read_to_string(self.compose_path()).unwrap_or_default();
        Self::registry_entry_enabled_in(
            &compose,
            self.env_value("REGISTRY_ENTRY_ENABLED").as_deref(),
        )
    }

    /// 统一入口对外端口（`.env.offline` 的 `REGISTRY_ENTRY_PORT`，默认 31820）
    pub fn registry_entry_port(&self) -> u16 {
        self.env_value("REGISTRY_ENTRY_PORT")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(REGISTRY_ENTRY_DEFAULT_PORT)
    }

    /// 统一入口元数据使用的对外 base（`.env.offline` 的 `REGISTRY_PUBLIC_BASE_URL`）
    pub fn registry_public_base_url(&self) -> Option<String> {
        self.env_value("REGISTRY_PUBLIC_BASE_URL")
            .filter(|v| !v.trim().is_empty())
    }

    /// 需要启动的服务列表（可选 pingap 入口、可选 python-mirror、可选统一入口）
    fn service_names(&self) -> Vec<String> {
        let mut names = vec!["verdaccio".to_string(), "devpi".to_string()];
        if self.ingress_enabled() {
            names.push("pingap".to_string());
        }
        if self.python_mirror_enabled() {
            names.push(PYTHON_MIRROR_SERVICE.to_string());
        }
        if self.registry_entry_enabled() {
            names.push(REGISTRY_ENTRY_SERVICE.to_string());
        }
        names
    }

    /// 检查私服是否已安装（compose 与 .env.offline 都在）
    pub fn ensure_installed(&self) -> Result<()> {
        if !self.compose_path().is_file() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.compose.not_installed",
                    path = self.compose_path().display()
                )
            );
        }
        if !self.env_path().is_file() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.compose.config_missing",
                    path = self.env_path().display()
                )
            );
        }
        Ok(())
    }

    /// 启动私服服务（verdaccio + devpi，可选 pingap 入口）
    pub async fn up(&self) -> Result<()> {
        info!(
            "{}",
            t!(
                "pkg_registry.compose.starting",
                project = consts::PROJECT_NAME
            )
        );
        let services = self.service_names();
        self.manager
            .up_services(&services, false)
            .await
            .context(t!("pkg_registry.compose.start_failed"))
    }

    /// 停止并移除私服容器（含 profile=ingress 下的 pingap，保留数据卷目录）
    pub async fn down(&self) -> Result<()> {
        self.manager
            .stop_services_with_profiles(&["ingress"])
            .await
            .context(t!("pkg_registry.compose.stop_failed"))
    }

    /// 重启私服服务（含 profile=ingress 下已运行的 pingap）
    pub async fn restart(&self) -> Result<()> {
        // 重新生成统一入口元数据（覆盖文件修改后 restart 即生效）；校验失败则中止重启
        let compose = std::fs::read_to_string(self.compose_path()).unwrap_or_default();
        if Self::compose_has_service(&compose, REGISTRY_METADATA_SERVICE) {
            self.manager
                .run_compose_service_once(REGISTRY_METADATA_SERVICE)
                .await
                .context(t!("pkg_registry.compose.metadata_failed"))?;
        }
        self.manager
            .restart_services_with_profiles(&["ingress"])
            .await
            .context(t!("pkg_registry.compose.restart_failed"))
    }

    /// 等待服务容器变为 healthy（默认 compose 中容器名固定；启用 ingress 时含 pingap）
    pub async fn wait_healthy(&self, timeout_secs: u64) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        let mut container_names = vec!["packages-registry-verdaccio", "packages-registry-devpi"];
        if self.ingress_enabled() {
            container_names.push("packages-registry-pingap");
        }
        if self.python_mirror_enabled() {
            container_names.push("packages-registry-python-mirror");
        }
        if self.registry_entry_enabled() {
            container_names.push("packages-registry-entry");
        }
        loop {
            let mut all_healthy = true;
            for name in &container_names {
                let out = tokio::process::Command::new("docker")
                    .args(["inspect", "-f", "{{.State.Health.Status}}", name])
                    .output()
                    .await;
                let status = match out {
                    Ok(o) if o.status.success() => {
                        String::from_utf8_lossy(&o.stdout).trim().to_string()
                    }
                    _ => "missing".to_string(),
                };
                if status != "healthy" {
                    all_healthy = false;
                    break;
                }
            }
            if all_healthy {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                bail!(
                    "{}",
                    t!(
                        "pkg_registry.compose.health_timeout",
                        timeout = timeout_secs
                    )
                );
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    }

    /// 查询服务状态
    pub async fn status(&self) -> Result<Vec<ServiceInfo>> {
        self.manager
            .get_services_status()
            .await
            .context(t!("pkg_registry.compose.status_failed"))
    }

    /// `docker load` 一个镜像 tar
    pub async fn load_image_tar(&self, tar: &Path) -> Result<String> {
        self.manager.load_image(tar).await.with_context(|| {
            t!(
                "pkg_registry.compose.load_image_failed",
                path = tar.display()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEW_COMPOSE: &str = "services:\n  verdaccio:\n    image: v\n  devpi:\n    image: d\n  python-mirror:\n    image: p\n  registry-entry:\n    image: e\n";
    const OLD_COMPOSE: &str = "services:\n  verdaccio:\n    image: v\n  devpi:\n    image: d\n  pingap:\n    profiles: [ingress]\n";

    #[test]
    fn python_mirror_requires_the_service_in_the_bundle_compose() {
        // 老软件包（0.1.520 及以前）的 compose 没有该服务：无论开关如何都不能启动它
        assert!(!PkgRegistry::python_mirror_enabled_in(
            OLD_COMPOSE,
            Some("true")
        ));
        assert!(!PkgRegistry::python_mirror_enabled_in("", Some("true")));
        assert!(!PkgRegistry::python_mirror_enabled_in(OLD_COMPOSE, None));
    }

    #[test]
    fn python_mirror_switch_defaults_to_on_and_honours_disable_values() {
        assert!(
            PkgRegistry::python_mirror_enabled_in(NEW_COMPOSE, None),
            "未设置时默认启用"
        );
        assert!(PkgRegistry::python_mirror_enabled_in(
            NEW_COMPOSE,
            Some("true")
        ));
        for off in ["false", "FALSE", "0", "no", "Off", " false "] {
            assert!(
                !PkgRegistry::python_mirror_enabled_in(NEW_COMPOSE, Some(off)),
                "{off:?}"
            );
        }
    }

    #[test]
    fn compose_service_detection_matches_top_level_service_only() {
        assert!(PkgRegistry::compose_has_service(
            NEW_COMPOSE,
            "python-mirror"
        ));
        assert!(!PkgRegistry::compose_has_service(NEW_COMPOSE, "python"));
        // 名字作为前缀出现在别的服务下（更深的缩进）不算
        assert!(!PkgRegistry::compose_has_service(
            "services:\n  devpi:\n    python-mirror: x\n",
            "python-mirror"
        ));
    }

    #[test]
    fn registry_entry_requires_the_service_in_the_bundle_compose() {
        // 老软件包（0.1.541 及以前）的 compose 没有 registry-entry：无论开关如何都不能启动它
        assert!(!PkgRegistry::registry_entry_enabled_in(
            OLD_COMPOSE,
            Some("true")
        ));
        assert!(!PkgRegistry::registry_entry_enabled_in("", Some("true")));
        assert!(!PkgRegistry::registry_entry_enabled_in(OLD_COMPOSE, None));
    }

    #[test]
    fn registry_entry_switch_defaults_to_on_and_honours_disable_values() {
        assert!(
            PkgRegistry::registry_entry_enabled_in(NEW_COMPOSE, None),
            "未设置时默认启用"
        );
        assert!(PkgRegistry::registry_entry_enabled_in(
            NEW_COMPOSE,
            Some("true")
        ));
        for off in ["false", "FALSE", "0", "no", "Off", " false "] {
            assert!(
                !PkgRegistry::registry_entry_enabled_in(NEW_COMPOSE, Some(off)),
                "{off:?}"
            );
        }
    }
}
