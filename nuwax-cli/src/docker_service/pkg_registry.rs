//! 离线包私服（npm/PyPI）的 compose 项目操作封装。
//!
//! 私服是**独立 compose 项目**（project name = `packages-registry`），
//! 与主平台 `docker` 项目的启停完全解耦。

use anyhow::{Context, Result, bail};
use client_core::constants::pkg_registry as consts;
use client_core::container::{DockerManager, ServiceInfo};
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
                .context("初始化私服 compose 管理器失败")?;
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

    /// 检查私服是否已安装（compose 与 .env.offline 都在）
    pub fn ensure_installed(&self) -> Result<()> {
        if !self.compose_path().is_file() {
            bail!(
                "包私服尚未安装: 缺少 {}\n  请先执行: nuwax-cli pkg-registry install --bundle <path>",
                self.compose_path().display()
            );
        }
        if !self.env_path().is_file() {
            bail!(
                "包私服配置缺失: 缺少 {}\n  请先执行: nuwax-cli pkg-registry install --bundle <path>",
                self.env_path().display()
            );
        }
        Ok(())
    }

    /// 启动私服服务（verdaccio + devpi）
    pub async fn up(&self) -> Result<()> {
        info!("启动包私服 (project={}) ...", consts::PROJECT_NAME);
        let services = vec!["verdaccio".to_string(), "devpi".to_string()];
        self.manager
            .up_services(&services, false)
            .await
            .context("启动包私服失败")
    }

    /// 停止并移除私服容器（`compose down`，保留数据卷目录）
    pub async fn down(&self) -> Result<()> {
        self.manager.stop_services().await.context("停止包私服失败")
    }

    /// 重启私服服务
    pub async fn restart(&self) -> Result<()> {
        self.manager
            .restart_services()
            .await
            .context("重启包私服失败")
    }

    /// 等待两个服务容器变为 healthy（默认 compose 中容器名固定）
    pub async fn wait_healthy(&self, timeout_secs: u64) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
        loop {
            let mut all_healthy = true;
            for name in ["packages-registry-verdaccio", "packages-registry-devpi"] {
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
                    "等待包私服健康检查超时（{}s）。排查: docker logs packages-registry-devpi / packages-registry-verdaccio",
                    timeout_secs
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
            .context("查询包私服状态失败")
    }

    /// `docker load` 一个镜像 tar
    pub async fn load_image_tar(&self, tar: &Path) -> Result<String> {
        self.manager
            .load_image(tar)
            .await
            .with_context(|| format!("载入镜像失败: {}", tar.display()))
    }
}
