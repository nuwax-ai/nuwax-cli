//! `nuwax-cli pkg-registry env` — 把私服地址/超时接入 Docker Compose 主平台。
//!
//! 只修改平台部署目录下的三个文件，并用可识别的 marker 块保证：
//! - 幂等：重复 apply 不会重复追加；
//! - 可回退：remove 只删除本命令写入的块，不影响其它配置；
//! - 不破坏注释：采用文本块插入而非 serde_yaml 重写整份文件。
//!
//! 目标文件（platform-dir 默认 ./docker）：
//! - `.env`：记录 PACKAGES_REGISTRY_* 变量（便于查看和后续脚本复用）
//! - `config/rcoder/config.yml`：在服务 environment 映射中注入包源 env / 超时 env
//! - `docker-compose.yml`：在 rcoder 服务 environment 列表中注入同样的 env

use anyhow::{Context, Result, bail};
use std::fs;
use std::net::UdpSocket;
use std::path::Path;

use crate::docker_service::pkg_registry::PkgRegistry;

const MARK_START: &str = "# >>> nuwax-cli packages-registry managed >>>";
const MARK_END: &str = "# <<< nuwax-cli packages-registry managed <<<";

fn parse_env(content: &str) -> Vec<(String, String)> {
    content
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (k, v) = line.split_once('=')?;
            Some((k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        })
        .collect()
}

fn env_value(path: &Path, key: &str) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    parse_env(&content)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'))
}

/// 通过 UDP connect 获取默认路由所在本地 IP（不会真正发包）
fn detect_host_ip() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("10.255.255.255:1").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        None
    } else {
        Some(ip.to_string())
    }
}

/// 删除文档中的 managed 块（按 trim 后 marker 匹配，兼容不同缩进）
fn remove_marked_blocks(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut skipping = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == MARK_START {
            skipping = true;
            continue;
        }
        if skipping {
            if trimmed == MARK_END {
                skipping = false;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn count_marked_blocks(content: &str) -> usize {
    content.lines().filter(|l| l.trim() == MARK_START).count()
}

fn write_marked_env(path: &Path, block_lines: &[String]) -> Result<()> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("读取平台配置失败: {}", path.display()))?;
    let cleaned = remove_marked_blocks(&content);
    let mut out = cleaned.trim_end().to_string();
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(MARK_START);
    out.push('\n');
    for line in block_lines {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(MARK_END);
    out.push('\n');
    fs::write(path, out).with_context(|| format!("写入平台配置失败: {}", path.display()))
}

/// 在 config.yml 的每个 `environment:` 映射下注入 managed 块
fn patch_rcoder_config(
    path: &Path,
    env_lines: &[(&str, String)],
    remove_only: bool,
) -> Result<usize> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("读取 rcoder 配置失败: {}", path.display()))?;
    let cleaned = remove_marked_blocks(&content);
    if remove_only {
        fs::write(path, cleaned)
            .with_context(|| format!("写入 rcoder 配置失败: {}", path.display()))?;
        return Ok(0);
    }
    let mut out = String::with_capacity(cleaned.len() + 1024);
    let mut count = 0usize;
    for line in cleaned.lines() {
        out.push_str(line);
        out.push('\n');
        let trimmed = line.trim();
        let leading = line.len() - line.trim_start().len();
        if trimmed == "environment:" && leading >= 4 {
            let child_indent = " ".repeat(leading + 2);
            let marker_indent = " ".repeat(leading + 2);
            out.push_str(&format!("{marker_indent}{MARK_START}\n"));
            for (k, v) in env_lines {
                // JSON quote 是合法 YAML 双引号 scalar，避免值中的特殊字符破坏 YAML
                let quoted = serde_json::to_string(v).unwrap_or_else(|_| format!("{v:?}"));
                out.push_str(&format!("{child_indent}{k}: {quoted}\n"));
            }
            out.push_str(&format!("{marker_indent}{MARK_END}\n"));
            count += 1;
        }
    }
    if count == 0 {
        bail!(
            "未在 {} 中找到 `environment:` 配置块，无法注入包源 env",
            path.display()
        );
    }
    fs::write(path, out).with_context(|| format!("写入 rcoder 配置失败: {}", path.display()))?;
    Ok(count)
}

/// 在 docker-compose.yml 的 rcoder 服务 environment 列表下注入 managed 块
fn patch_platform_compose(
    path: &Path,
    env_lines: &[(&str, String)],
    remove_only: bool,
) -> Result<usize> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("读取平台 compose 失败: {}", path.display()))?;
    let cleaned = remove_marked_blocks(&content);
    if remove_only {
        fs::write(path, cleaned)
            .with_context(|| format!("写入平台 compose 失败: {}", path.display()))?;
        return Ok(0);
    }
    let lines: Vec<&str> = cleaned.lines().collect();
    let rcoder_idx = lines
        .iter()
        .position(|l| l.trim_end() == "  rcoder:")
        .with_context(|| format!("未在 {} 中找到 `  rcoder:` 服务", path.display()))?;
    let mut env_idx: Option<usize> = None;
    for (idx, line) in lines.iter().enumerate().skip(rcoder_idx + 1) {
        // 遇到下一个顶层服务（2 空格缩进的 key）就停止
        if line.starts_with("  ") && !line.starts_with("   ") && !line.trim().is_empty() {
            break;
        }
        if line.trim_end() == "    environment:" {
            env_idx = Some(idx);
            break;
        }
    }
    let env_idx = env_idx.with_context(|| {
        format!(
            "未在 {} 的 rcoder 服务中找到 `    environment:` 段",
            path.display()
        )
    })?;
    let mut out = String::with_capacity(cleaned.len() + 1024);
    for (idx, line) in lines.iter().enumerate() {
        out.push_str(line);
        out.push('\n');
        if idx == env_idx {
            out.push_str(&format!("      {MARK_START}\n"));
            for (k, v) in env_lines {
                if v.contains('\n') || v.contains(' ') {
                    // compose 列表值含空格/换行需引号；私服地址不应出现，防御性拒绝
                    bail!("env 值包含空格或换行，拒绝写入 compose: {k}");
                }
                out.push_str(&format!("      - {k}={v}\n"));
            }
            out.push_str(&format!("      {MARK_END}\n"));
        }
    }
    fs::write(path, out).with_context(|| format!("写入平台 compose 失败: {}", path.display()))?;
    Ok(1)
}

fn build_env_lines(
    host: &str,
    mode: &str,
    npm_port: u16,
    pypi_port: u16,
) -> Vec<(&'static str, String)> {
    let index = format!("http://{host}:{pypi_port}/root/pypi/+simple/");
    let npm = format!("http://{host}:{npm_port}");
    // 与 K8s chart packagesRegistry.clientTimeouts 默认值保持一致
    let (npm_retries, npm_timeout, pip_retries, pip_timeout, uv_timeout) = if mode == "online" {
        ("1", "120000", "1", "60", "60")
    } else {
        ("0", "15000", "0", "15", "15")
    };
    vec![
        ("npm_config_registry", npm),
        ("npm_config_fetch_retries", npm_retries.to_string()),
        ("npm_config_fetch_timeout", npm_timeout.to_string()),
        ("PIP_INDEX_URL", index.clone()),
        ("PIP_TRUSTED_HOST", host.to_string()),
        ("PIP_RETRIES", pip_retries.to_string()),
        ("PIP_TIMEOUT", pip_timeout.to_string()),
        ("UV_INDEX_URL", index.clone()),
        ("UV_DEFAULT_INDEX", index),
        ("UV_HTTP_TIMEOUT", uv_timeout.to_string()),
    ]
}

pub fn run_env(
    apply: bool,
    remove: bool,
    status: bool,
    platform_dir: &Path,
    host: Option<&str>,
) -> Result<()> {
    if [apply, remove, status].iter().filter(|x| **x).count() > 1 {
        bail!("--apply / --remove / --status 只能选一个");
    }
    let do_apply = apply;
    let do_remove = remove;
    let _ = status; // 默认（或显式 --status）展示状态

    let platform_dir = platform_dir.to_path_buf();
    let env_path = platform_dir.join(".env");
    let rcoder_cfg = platform_dir
        .join("config")
        .join("rcoder")
        .join("config.yml");
    let compose_path = platform_dir.join("docker-compose.yml");

    if do_remove {
        for p in [&rcoder_cfg, &compose_path, &env_path] {
            if !p.is_file() {
                continue;
            }
            if p == &env_path {
                let content = fs::read_to_string(p)?;
                fs::write(p, remove_marked_blocks(&content))?;
            } else if p == &rcoder_cfg {
                patch_rcoder_config(p, &[], true)?;
            } else {
                patch_platform_compose(p, &[], true)?;
            }
            println!("已移除包私服接入配置: {}", p.display());
        }
        println!("请重启 rcoder 容器使配置生效（或执行 nuwax-cli docker-service restart）");
        return Ok(());
    }

    let reg = PkgRegistry::new()?;
    let reg_env = reg.env_path();
    if !reg_env.is_file() {
        bail!(
            "未找到私服配置 {}。请先执行: nuwax-cli pkg-registry install --package <软件包>",
            reg_env.display()
        );
    }
    let mode = env_value(&reg_env, "REGISTRY_MODE").unwrap_or_else(|| "offline".to_string());
    if mode != "online" && mode != "offline" {
        bail!("私服配置 REGISTRY_MODE 非法: {mode}");
    }
    let npm_port: u16 = env_value(&reg_env, "VERDACCIO_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(4873);
    let pypi_port: u16 = env_value(&reg_env, "DEVPI_PORT")
        .and_then(|v| v.parse().ok())
        .unwrap_or(3141);

    if !do_apply {
        // status 模式
        let enabled = env_value(&env_path, "PACKAGES_REGISTRY_ENABLED").unwrap_or_default();
        let stored_host = env_value(&env_path, "PACKAGES_REGISTRY_HOST").unwrap_or_default();
        let cfg_blocks = fs::read_to_string(&rcoder_cfg)
            .map(|s| count_marked_blocks(&s))
            .unwrap_or(0);
        let compose_blocks = fs::read_to_string(&compose_path)
            .map(|s| count_marked_blocks(&s))
            .unwrap_or(0);
        println!(
            "包私服平台接入状态 (platform-dir={}):",
            platform_dir.display()
        );
        println!("  私服模式: {mode}  npm端口: {npm_port}  PyPI端口: {pypi_port}");
        if stored_host.is_empty() {
            println!("  平台接入: 未接入（执行 nuwax-cli pkg-registry env --apply）");
        } else {
            println!(
                "  平台接入: {}, host={stored_host}",
                if enabled == "true" {
                    "已启用"
                } else {
                    "已关闭"
                }
            );
            println!("  npm/pnpm: http://{stored_host}:{npm_port}");
            println!("  pip/uv  : http://{stored_host}:{pypi_port}/root/pypi/+simple/");
            println!("  rcoder config.yml 注入块: {cfg_blocks}（期望 >=3）");
            println!("  docker-compose.yml rcoder 注入块: {compose_blocks}（期望 1）");
        }
        return Ok(());
    }

    // apply
    if !env_path.is_file() || !rcoder_cfg.is_file() || !compose_path.is_file() {
        bail!(
            "平台部署目录不完整: 需要 {}、{}、{} 都存在（可用 --platform-dir 指定）",
            env_path.display(),
            rcoder_cfg.display(),
            compose_path.display()
        );
    }
    let existing_host = env_value(&env_path, "PACKAGES_REGISTRY_HOST");
    let host = match host {
        Some(h) => h.to_string(),
        None if existing_host.is_some() => existing_host.unwrap(),
        None => detect_host_ip()
            .context("无法自动探测宿主机 IP，请显式传入 --host <平台容器可访问的宿主机IP或域名>")?,
    };
    if !valid_host(&host) {
        bail!("host 含非法字符: {host}");
    }

    let env_lines = build_env_lines(&host, &mode, npm_port, pypi_port);
    let env_block: Vec<String> = vec![
        "PACKAGES_REGISTRY_ENABLED=true".to_string(),
        format!("PACKAGES_REGISTRY_MODE={mode}"),
        format!("PACKAGES_REGISTRY_HOST={host}"),
        format!("PACKAGES_REGISTRY_NPM_URL=http://{host}:{npm_port}"),
        format!("PACKAGES_REGISTRY_PYPI_INDEX_URL=http://{host}:{pypi_port}/root/pypi/+simple/"),
        format!("PACKAGES_REGISTRY_PYPI_TRUSTED_HOST={host}"),
    ];
    write_marked_env(&env_path, &env_block)?;
    let cfg_blocks = patch_rcoder_config(&rcoder_cfg, &env_lines, false)?;
    let compose_blocks = patch_platform_compose(&compose_path, &env_lines, false)?;

    println!("✅ 已把包私服接入平台配置:");
    println!("  platform-dir: {}", platform_dir.display());
    println!(
        "  模式: {mode}  访问地址: http://{host}:{npm_port} (npm) / http://{host}:{pypi_port}/root/pypi/+simple/ (PyPI)"
    );
    println!(
        "  已更新文件: {}/.env, {}/config/rcoder/config.yml ({cfg_blocks} 处), {}/docker-compose.yml ({compose_blocks} 处)",
        platform_dir.display(),
        platform_dir.display(),
        platform_dir.display()
    );
    println!(
        "  下一步请重启 rcoder 使配置生效: cd {} && docker compose up -d rcoder",
        platform_dir.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_marked_blocks_handles_indent_and_preserves_other_lines() {
        let s = "a: 1\n  # >>> nuwax-cli packages-registry managed >>>\n  K: \"v\"\n  # <<< nuwax-cli packages-registry managed <<<\nb: 2\n";
        let out = remove_marked_blocks(s);
        assert_eq!(out, "a: 1\nb: 2\n");
    }

    #[test]
    fn build_env_lines_keys_are_complete() {
        let lines = build_env_lines("10.0.0.5", "offline", 4873, 3141);
        let names: Vec<&str> = lines.iter().map(|(k, _)| *k).collect();
        assert_eq!(names.len(), 10);
        assert!(names.contains(&"npm_config_registry"));
        assert!(names.contains(&"UV_HTTP_TIMEOUT"));
        let lines_on = build_env_lines("h", "online", 4873, 3141);
        let map: std::collections::HashMap<_, _> = lines_on.into_iter().collect();
        assert_eq!(
            map.get("npm_config_fetch_timeout").map(String::as_str),
            Some("120000")
        );
    }

    #[test]
    fn patch_rcoder_config_inserts_per_environment_block() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-env-cfg-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let cfg = tmp.join("config.yml");
        fs::write(
            &cfg,
            "docker_config:\n  services:\n    a:\n      environment:\n        A: \"1\"\n    b:\n      environment:\n        B: \"2\"\n",
        )
        .unwrap();
        let env = build_env_lines("10.0.0.5", "offline", 4873, 3141);
        let n = patch_rcoder_config(&cfg, &env, false).unwrap();
        assert_eq!(n, 2);
        let out = fs::read_to_string(&cfg).unwrap();
        assert_eq!(count_marked_blocks(&out), 2);
        let n2 = patch_rcoder_config(&cfg, &env, false).unwrap();
        assert_eq!(n2, 2);
        assert_eq!(count_marked_blocks(&fs::read_to_string(&cfg).unwrap()), 2);
        // remove only managed blocks
        patch_rcoder_config(&cfg, &[], true).unwrap();
        let out = fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            out,
            "docker_config:\n  services:\n    a:\n      environment:\n        A: \"1\"\n    b:\n      environment:\n        B: \"2\"\n"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}
