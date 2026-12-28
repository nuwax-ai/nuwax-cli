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

    /// 需要启动的服务列表（可选 pingap）
    fn service_names(&self) -> Vec<String> {
        let mut names = vec!["verdaccio".to_string(), "devpi".to_string()];
        if self.ingress_enabled() {
            names.push("pingap".to_string());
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
