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
use std::collections::HashSet;
use std::fs;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};

use crate::docker_service::pkg_registry::PkgRegistry;
use rust_i18n::t;

const MARK_START: &str = "# >>> nuwax-cli packages-registry managed >>>";
const MARK_END: &str = "# <<< nuwax-cli packages-registry managed <<<";
/// Backup prefix written inside a managed block for values that were present before
/// `env --apply` (e.g. the public default mirror variables). `env --remove` restores them.
const ORIG_PREFIX: &str = "#@orig ";
/// 已被取代的键：旧版 CLI 注入过、或旧模板自带的包源变量，当前不再输出。
///
/// 匹配规则与托管键相同——原有行备份进 managed 块并注释掉（`env --remove` 时恢复）。
/// 否则这些行会留在托管块外继续生效，或与托管块里的新键同时出现。
/// - `PIP_TIMEOUT`：pip 不识别该变量，已由 `PIP_DEFAULT_TIMEOUT` 取代。
const SUPERSEDED_KEYS: &[&str] = &[
    "PIP_TIMEOUT",
    // 统一入口元数据与直连 python-mirror 互斥，切换时要把另一侧的旧值接管并移除
    "UV_PYTHON_INSTALL_MIRROR",
    "UV_PYTHON_DOWNLOADS_JSON_URL",
];

/// environment 段内需要接管的原有行对应的键：本次要输出的托管键 + 已被取代的键。
fn superseded_keys<'k>(env_lines: &[(&'k str, String)]) -> HashSet<&'k str> {
    env_lines
        .iter()
        .map(|(k, _)| *k)
        .chain(SUPERSEDED_KEYS.iter().copied())
        .collect()
}

/// 更新私服 `.env.offline` 中的单个键（不存在则追加），用于同步 `REGISTRY_PUBLIC_BASE_URL`。
fn set_env_key(env_path: &Path, key: &str, value: &str) -> Result<()> {
    let content = fs::read_to_string(env_path).with_context(|| {
        t!(
            "pkg_registry.cmd.read_env_failed",
            path = env_path.display()
        )
    })?;
    let key = key.trim();
    let mut out = String::with_capacity(content.len() + key.len() + value.len() + 2);
    let mut replaced = false;
    for line in content.lines() {
        let line_key = line.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
        if !replaced && line_key == key {
            out.push_str(key);
            out.push('=');
            out.push_str(value);
            replaced = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !replaced {
        out.push_str(key);
        out.push('=');
        out.push_str(value);
        out.push('\n');
    }
    fs::write(env_path, out).with_context(|| {
        t!(
            "pkg_registry.cmd.write_env_failed",
            path = env_path.display()
        )
    })?;
    Ok(())
}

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
pub(crate) fn detect_host_ip() -> Option<String> {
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
    let had_trailing_newline = content.ends_with('\n');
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
    if !had_trailing_newline && out.ends_with('\n') {
        out.pop();
    }
    out
}

fn count_marked_blocks(content: &str) -> usize {
    content.lines().filter(|l| l.trim() == MARK_START).count()
}

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Resolve a path relative to platform-dir unless already absolute.
fn resolve_platform_path(platform_dir: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        platform_dir.join(path)
    }
}

fn resolve_rcoder_config(platform_dir: &Path, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        let path = resolve_platform_path(platform_dir, path);
        if !path.is_file() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.env.rcoder_config_not_found",
                    path = path.display()
                )
            );
        }
        return Ok(path);
    }
    for rel in ["config/rcoder/config.yml", "rcoder/config.yml"] {
        let path = platform_dir.join(rel);
        if path.is_file() {
            return Ok(path);
        }
    }
    bail!(
        "{}",
        t!(
            "pkg_registry.env.rcoder_config_not_found_tried",
            path = platform_dir.join("config/rcoder/config.yml").display()
        )
    )
}

fn resolve_compose_files(platform_dir: &Path, explicit: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if !explicit.is_empty() {
        let mut out = Vec::new();
        for raw in explicit {
            let path = resolve_platform_path(platform_dir, raw);
            if !path.is_file() {
                bail!(
                    "{}",
                    t!(
                        "pkg_registry.env.compose_file_not_found",
                        path = path.display()
                    )
                );
            }
            if !out.contains(&path) {
                out.push(path);
            }
        }
        return Ok(out);
    }
    let candidates = [
        "docker-compose.yml",
        "docker-compose-test.yml",
        "docker-compose-image-test.yml",
    ];
    let found: Vec<PathBuf> = candidates
        .iter()
        .map(|name| platform_dir.join(name))
        .filter(|path| path.is_file())
        .collect();
    if found.is_empty() {
        bail!(
            "{}",
            t!(
                "pkg_registry.env.compose_file_not_found_tried",
                tried = candidates.join(" / ")
            )
        );
    }
    Ok(found)
}

/// Remove managed blocks, restoring any backed-up original lines (config/compose only).
fn remove_marked_blocks_restore(content: &str) -> String {
    let had_trailing_newline = content.ends_with('\n');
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
                continue;
            }
            if let Some(pos) = line.find(ORIG_PREFIX) {
                out.push_str(&line[pos + ORIG_PREFIX.len()..]);
                out.push('\n');
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !had_trailing_newline && out.ends_with('\n') {
        out.pop();
    }
    out
}

fn write_marked_env(path: &Path, block_lines: &[String]) -> Result<()> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(err).with_context(|| {
                t!(
                    "pkg_registry.env.read_platform_config_failed",
                    path = path.display()
                )
            });
        }
    };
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
    fs::write(path, out).with_context(|| {
        t!(
            "pkg_registry.env.write_platform_config_failed",
            path = path.display()
        )
    })
}

/// 在 config.yml 的每个 `environment:` 映射下注入 managed 块。
/// 如果原有同名 key（例如默认公网镜像示例值）或已被取代的 key（见 [`SUPERSEDED_KEYS`]），
/// 会备份进 managed 块并替换，避免 YAML 重复 key 或旧键继续生效；
/// `remove_only` 时移除 managed 块并恢复被替换的原值。
fn patch_rcoder_config(
    path: &Path,
    env_lines: &[(&str, String)],
    remove_only: bool,
) -> Result<usize> {
    let content = fs::read_to_string(path).with_context(|| {
        t!(
            "pkg_registry.env.read_rcoder_config_failed",
            path = path.display()
        )
    })?;
    if remove_only {
        fs::write(path, remove_marked_blocks_restore(&content)).with_context(|| {
            t!(
                "pkg_registry.env.write_rcoder_config_failed",
                path = path.display()
            )
        })?;
        return Ok(0);
    }
    let cleaned = remove_marked_blocks_restore(&content);
    let managed_keys = superseded_keys(env_lines);
    let lines: Vec<&str> = cleaned.lines().collect();
    let had_trailing_newline = cleaned.ends_with('\n');
    let mut out = String::with_capacity(cleaned.len() + 2048);
    let mut count = 0usize;
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        let leading = leading_spaces(line);
        out.push_str(line);
        out.push('\n');
        if trimmed == "environment:" && leading >= 4 {
            let child_indent = " ".repeat(leading + 2);
            let mut next = idx + 1;
            let mut block = Vec::new();
            while next < lines.len() {
                let l = lines[next];
                if !l.trim().is_empty() && leading_spaces(l) <= leading {
                    break;
                }
                block.push(l);
                next += 1;
            }
            let mut backups = Vec::new();
            let mut kept = Vec::new();
            let mut pending_comments: Vec<&str> = Vec::new();
            for l in block {
                let t = l.trim();
                if t.starts_with('#') {
                    pending_comments.push(l);
                    continue;
                }
                let mut matched = false;
                if !t.is_empty()
                    && !t.starts_with('-')
                    && leading_spaces(l) > leading
                    && let Some((key, _)) = t.split_once(':')
                    && managed_keys.contains(key.trim())
                {
                    backups.append(&mut pending_comments);
                    backups.push(l);
                    matched = true;
                }
                if matched {
                    continue;
                }
                kept.append(&mut pending_comments);
                kept.push(l);
            }
            kept.extend(pending_comments);
            out.push_str(&format!("{child_indent}{MARK_START}\n"));
            for backup in backups {
                out.push_str(&format!("{child_indent}{ORIG_PREFIX}{backup}\n"));
            }
            for (k, v) in env_lines {
                // JSON quote 是合法 YAML 双引号 scalar，避免值中的特殊字符破坏 YAML
                let quoted = serde_json::to_string(v).unwrap_or_else(|_| format!("{v:?}"));
                out.push_str(&format!("{child_indent}{k}: {quoted}\n"));
            }
            out.push_str(&format!("{child_indent}{MARK_END}\n"));
            for l in kept {
                out.push_str(l);
                out.push('\n');
            }
            count += 1;
            idx = next;
            continue;
        }
        idx += 1;
    }
    if count == 0 {
        bail!(
            "{}",
            t!(
                "pkg_registry.env.environment_block_not_found",
                path = path.display()
            )
        );
    }
    if !had_trailing_newline && out.ends_with('\n') {
        out.pop();
    }
    fs::write(path, out).with_context(|| {
        t!(
            "pkg_registry.env.write_rcoder_config_failed",
            path = path.display()
        )
    })?;
    Ok(count)
}

/// 在 Compose 的 rcoder 服务 environment 列表下注入 managed 块。
/// 如果原有同名 `- KEY=VALUE` 项（例如默认公网镜像示例值）或已被取代的 key
/// （见 [`SUPERSEDED_KEYS`]），会备份进 managed 块并替换，避免重复条目覆盖注入值
/// 或旧键继续生效；`remove_only` 时移除 managed 块并恢复被替换的原项。
fn patch_platform_compose(
    path: &Path,
    env_lines: &[(&str, String)],
    remove_only: bool,
) -> Result<usize> {
    let content = fs::read_to_string(path).with_context(|| {
        t!(
            "pkg_registry.env.read_platform_compose_failed",
            path = path.display()
        )
    })?;
    if remove_only {
        fs::write(path, remove_marked_blocks_restore(&content)).with_context(|| {
            t!(
                "pkg_registry.env.write_platform_compose_failed",
                path = path.display()
            )
        })?;
        return Ok(0);
    }
    let cleaned = remove_marked_blocks_restore(&content);
    let lines: Vec<&str> = cleaned.lines().collect();
    let rcoder_idx = lines
        .iter()
        .position(|l| l.trim_end() == "  rcoder:")
        .with_context(|| {
            t!(
                "pkg_registry.env.rcoder_service_not_found",
                path = path.display()
            )
        })?;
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
        t!(
            "pkg_registry.env.rcoder_environment_not_found",
            path = path.display()
        )
    })?;
    let managed_keys = superseded_keys(env_lines);
    let mut next = env_idx + 1;
    let mut block = Vec::new();
    while next < lines.len() {
        let l = lines[next];
        if !l.trim().is_empty() && leading_spaces(l) <= 4 {
            break;
        }
        block.push(l);
        next += 1;
    }
    let mut backups = Vec::new();
    let mut kept = Vec::new();
    let mut pending_comments: Vec<&str> = Vec::new();
    for l in block {
        let t = l.trim();
        if t.starts_with('#') {
            pending_comments.push(l);
            continue;
        }
        let mut matched = false;
        if let Some(rest) = t.strip_prefix("- ")
            && let Some((key, _)) = rest.split_once('=')
            && managed_keys.contains(key.trim())
        {
            backups.append(&mut pending_comments);
            backups.push(l);
            matched = true;
        }
        if matched {
            continue;
        }
        kept.append(&mut pending_comments);
        kept.push(l);
    }
    kept.extend(pending_comments);
    for (k, v) in env_lines {
        if v.contains('\n') || v.contains(' ') {
            // compose 列表值含空格/换行需引号；私服地址不应出现，防御性拒绝
            bail!(
                "{}",
                t!("pkg_registry.env.env_value_has_whitespace", key = k)
            );
        }
    }
    let had_trailing_newline = cleaned.ends_with('\n');
    let mut out = String::with_capacity(cleaned.len() + 2048);
    for line in &lines[..=env_idx] {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&format!("      {MARK_START}\n"));
    for backup in backups {
        out.push_str(&format!("      {ORIG_PREFIX}{backup}\n"));
    }
    for (k, v) in env_lines {
        out.push_str(&format!("      - {k}={v}\n"));
    }
    out.push_str(&format!("      {MARK_END}\n"));
    for l in kept {
        out.push_str(l);
        out.push('\n');
    }
    for line in &lines[next..] {
        out.push_str(line);
        out.push('\n');
    }
    if !had_trailing_newline && out.ends_with('\n') {
        out.pop();
    }
    fs::write(path, out).with_context(|| {
        t!(
            "pkg_registry.env.write_platform_compose_failed",
            path = path.display()
        )
    })?;
    Ok(1)
}

fn valid_http_url(value: &str, label: &str) -> Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || !(trimmed.starts_with("http://") || trimmed.starts_with("https://"))
    {
        bail!(
            "{}",
            t!("pkg_registry.env.invalid_url", label = label, value = value)
        );
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    let hostport = rest.split('/').next().unwrap_or("");
    if hostport.is_empty() {
        bail!(
            "{}",
            t!(
                "pkg_registry.env.url_missing_host",
                label = label,
                value = value
            )
        );
    }
    if let Some(ipv6) = hostport.strip_prefix('[') {
        let Some(end) = ipv6.find(']') else {
            bail!(
                "{}",
                t!(
                    "pkg_registry.env.url_ipv6_missing_bracket",
                    label = label,
                    value = value
                )
            );
        };
        if ipv6[..end].is_empty() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.env.url_missing_host",
                    label = label,
                    value = value
                )
            );
        }
    } else if hostport.split(':').next().unwrap_or("").is_empty() {
        bail!(
            "{}",
            t!(
                "pkg_registry.env.url_missing_host",
                label = label,
                value = value
            )
        );
    }
    Ok(())
}

/// 从 http(s) URL 中提取 host（不含端口/路径；IPv6 保留方括号）
fn url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let hostport = rest.split('/').next()?;
    if let Some(ipv6) = hostport.strip_prefix('[') {
        let end = ipv6.find(']')?;
        let host = &ipv6[..end];
        return (!host.is_empty()).then(|| format!("[{host}]"));
    }
    let host = hostport.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

fn build_env_lines_for(
    npm_url: &str,
    pypi_url: &str,
    mode: &str,
    ca_cert_path: Option<&str>,
    python_mirror_url: Option<&str>,
    python_downloads_json_url: Option<&str>,
) -> Vec<(&'static str, String)> {
    // 与 K8s chart packagesRegistry.clientTimeouts 默认值保持一致
    let (npm_retries, npm_timeout, pip_retries, pip_timeout, uv_timeout) = if mode == "online" {
        // 首次回源可能触发 devpi 拉取上游全量项目列表（耗时数十秒），
        // pip/uv 超时需不小于 devpi 的 DEVPI_REQUEST_TIMEOUT（默认 180s）。
        ("1", "120000", "1", "180", "180")
    } else {
        ("0", "15000", "0", "15", "15")
    };
    let mut lines = vec![
        ("npm_config_registry", npm_url.to_string()),
        ("BUN_CONFIG_REGISTRY", npm_url.to_string()),
        ("npm_config_fetch_retries", npm_retries.to_string()),
        ("npm_config_fetch_timeout", npm_timeout.to_string()),
        ("PIP_INDEX_URL", pypi_url.to_string()),
    ];
    if pypi_url.starts_with("http://")
        && let Some(host) = url_host(pypi_url)
    {
        lines.push(("PIP_TRUSTED_HOST", host));
    }
    lines.extend([
        ("PIP_RETRIES", pip_retries.to_string()),
        ("PIP_DEFAULT_TIMEOUT", pip_timeout.to_string()),
        ("UV_INDEX_URL", pypi_url.to_string()),
        ("UV_DEFAULT_INDEX", pypi_url.to_string()),
        ("UV_HTTP_TIMEOUT", uv_timeout.to_string()),
    ]);
    if let Some(ca) = ca_cert_path.filter(|s| !s.trim().is_empty()) {
        lines.push(("NODE_EXTRA_CA_CERTS", ca.trim().to_string()));
        lines.push(("PIP_CERT", ca.trim().to_string()));
        lines.push(("SSL_CERT_FILE", ca.trim().to_string()));
        lines.push(("UV_NATIVE_TLS", "1".to_string()));
    }
    // Python 解释器（软件包 ≥ 0.1.541 的 python-mirror / ≥ 0.1.542 的 registry-entry）：
    // 优先用统一入口的 uv 下载元数据（UV_PYTHON_DOWNLOADS_JSON_URL，不能与
    // UV_PYTHON_INSTALL_MIRROR 同时设置）；老数据包没有元数据模板时回退静态路径镜像。
    if let Some(url) = python_downloads_json_url.filter(|s| !s.trim().is_empty()) {
        lines.push(("UV_PYTHON_DOWNLOADS_JSON_URL", url.trim().to_string()));
    } else if let Some(url) = python_mirror_url.filter(|s| !s.trim().is_empty()) {
        lines.push(("UV_PYTHON_INSTALL_MIRROR", url.trim().to_string()));
    }
    lines
}

#[allow(dead_code)]
fn build_env_lines(
    host: &str,
    mode: &str,
    npm_port: u16,
    pypi_port: u16,
) -> Vec<(&'static str, String)> {
    let index = format!("http://{host}:{pypi_port}/root/pypi/+simple/");
    let npm = format!("http://{host}:{npm_port}");
    build_env_lines_for(&npm, &index, mode, None, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn run_env(
    apply: bool,
    remove: bool,
    status: bool,
    platform_dir: &Path,
    host: Option<&str>,
    npm_url_arg: Option<&str>,
    pypi_url_arg: Option<&str>,
    ca_cert_path: Option<&str>,
    compose_file_args: &[PathBuf],
    rcoder_config_arg: Option<&Path>,
) -> Result<()> {
    if [apply, remove, status].iter().filter(|x| **x).count() > 1 {
        bail!("{}", t!("pkg_registry.env.only_one_action"));
    }
    let do_apply = apply;
    let do_remove = remove;
    let _ = status; // 默认（或显式 --status）展示状态

    let platform_dir = platform_dir.to_path_buf();
    if !platform_dir.is_dir() {
        bail!(
            "{}",
            t!(
                "pkg_registry.env.platform_dir_not_found",
                path = platform_dir.display()
            )
        );
    }
    let env_path = platform_dir.join(".env");
    let rcoder_cfg = resolve_rcoder_config(&platform_dir, rcoder_config_arg)?;
    let compose_paths = resolve_compose_files(&platform_dir, compose_file_args)?;

    if do_remove {
        if env_path.is_file() {
            let content = fs::read_to_string(&env_path)?;
            fs::write(&env_path, remove_marked_blocks(&content))?;
            println!(
                "{}",
                t!("pkg_registry.env.removed_config", path = env_path.display())
            );
        }
        patch_rcoder_config(&rcoder_cfg, &[], true)?;
        println!(
            "{}",
            t!(
                "pkg_registry.env.removed_config",
                path = rcoder_cfg.display()
            )
        );
        for compose_path in &compose_paths {
            patch_platform_compose(compose_path, &[], true)?;
            println!(
                "{}",
                t!(
                    "pkg_registry.env.removed_config",
                    path = compose_path.display()
                )
            );
        }
        println!("{}", t!("pkg_registry.env.restart_rcoder_hint_remove"));
        return Ok(());
    }

    let reg = PkgRegistry::new()?;
    let reg_env = reg.env_path();
    if !reg_env.is_file() {
        bail!(
            "{}",
            t!(
                "pkg_registry.env.registry_config_not_found",
                path = reg_env.display()
            )
        );
    }
    let mode = env_value(&reg_env, "REGISTRY_MODE").unwrap_or_else(|| "offline".to_string());
    if mode != "online" && mode != "offline" {
        bail!(
            "{}",
            t!("pkg_registry.env.invalid_registry_mode", mode = mode)
        );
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
        let compose_blocks: usize = compose_paths
            .iter()
            .map(|p| {
                fs::read_to_string(p)
                    .map(|s| count_marked_blocks(&s))
                    .unwrap_or(0)
            })
            .sum();
        println!(
            "{}",
            t!(
                "pkg_registry.env.status_title",
                path = platform_dir.display()
            )
        );
        println!(
            "{}",
            t!(
                "pkg_registry.env.status_mode",
                mode = mode,
                npm_port = npm_port,
                pypi_port = pypi_port
            )
        );
        println!(
            "{}",
            t!(
                "pkg_registry.env.status_rcoder_config",
                path = rcoder_cfg.display()
            )
        );
        println!(
            "{}",
            t!(
                "pkg_registry.env.status_compose_files",
                files = compose_paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        );
        if stored_host.is_empty() && env_value(&env_path, "PACKAGES_REGISTRY_NPM_URL").is_none() {
            println!("{}", t!("pkg_registry.env.status_not_integrated"));
        } else {
            println!(
                "{}",
                t!(
                    "pkg_registry.env.status_integration",
                    state = if enabled == "true" {
                        t!("pkg_registry.env.state_enabled")
                    } else {
                        t!("pkg_registry.env.state_disabled")
                    },
                    host = stored_host
                )
            );
            let stored_npm = env_value(&env_path, "PACKAGES_REGISTRY_NPM_URL")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("http://{stored_host}:{npm_port}"));
            let stored_pypi = env_value(&env_path, "PACKAGES_REGISTRY_PYPI_INDEX_URL")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("http://{stored_host}:{pypi_port}/root/pypi/+simple/"));
            println!("  npm/pnpm: {stored_npm}");
            println!("  pip/uv  : {stored_pypi}");
            if reg.python_mirror_enabled() {
                println!(
                    "{}",
                    t!(
                        "pkg_registry.env.status_python_mirror",
                        port = reg.python_mirror_port()
                    )
                );
            }
            if reg.registry_entry_enabled() {
                println!(
                    "{}",
                    t!(
                        "pkg_registry.env.status_entry",
                        port = reg.registry_entry_port()
                    )
                );
            }
            if let Some(ca) =
                env_value(&env_path, "PACKAGES_REGISTRY_CA_CERT_PATH").filter(|s| !s.is_empty())
            {
                println!("{}", t!("pkg_registry.env.status_ca_cert", path = ca));
            }
            println!(
                "{}",
                t!("pkg_registry.env.status_rcoder_blocks", count = cfg_blocks)
            );
            println!(
                "{}",
                t!(
                    "pkg_registry.env.status_compose_blocks",
                    count = compose_blocks
                )
            );
        }
        return Ok(());
    }

    // apply
    let existing_host = env_value(&env_path, "PACKAGES_REGISTRY_HOST");
    let legacy_host_needed = host.is_some() || npm_url_arg.is_none() || pypi_url_arg.is_none();
    let host = if legacy_host_needed {
        match host {
            Some(h) => h.to_string(),
            None => match existing_host.as_deref().filter(|h| !h.is_empty()) {
                Some(h) => h.to_string(),
                None => detect_host_ip().context(t!("pkg_registry.env.host_detect_failed"))?,
            },
        }
    } else {
        existing_host.clone().unwrap_or_default()
    };
    if !host.is_empty() && !valid_host(&host) {
        bail!("{}", t!("pkg_registry.env.invalid_host", host = host));
    }
    let entry_enabled = reg.registry_entry_enabled();
    let entry_port = reg.registry_entry_port();
    let legacy_npm = format!("http://{host}:{npm_port}");
    let legacy_pypi = format!("http://{host}:{pypi_port}/root/pypi/+simple/");
    let unified_npm = format!("http://{host}:{entry_port}/npm/");
    let unified_pypi = format!("http://{host}:{entry_port}/pypi/simple/");
    let npm_url = match npm_url_arg {
        Some(u) => {
            valid_http_url(u, "--npm-url")?;
            u.trim().trim_end_matches('/').to_string()
        }
        None => {
            if entry_enabled && !host.is_empty() {
                unified_npm.clone()
            } else {
                legacy_npm.clone()
            }
        }
    };
    let pypi_url = match pypi_url_arg {
        Some(u) => {
            valid_http_url(u, "--pypi-url")?;
            u.trim().to_string()
        }
        None => {
            if entry_enabled && !host.is_empty() {
                unified_pypi.clone()
            } else {
                legacy_pypi.clone()
            }
        }
    };
    if let Some(ca) = ca_cert_path
        && (ca.trim().is_empty() || ca.chars().any(|c| c.is_whitespace() || c.is_control()))
    {
        bail!("{}", t!("pkg_registry.env.invalid_ca_cert_path", path = ca));
    }

    // Python 解释器：统一入口启用且 python-mirror 未关闭时走入口；
    // 有元数据模板优先注入 UV_PYTHON_DOWNLOADS_JSON_URL，老数据包回退 <base>/python；
    // 未启用统一入口时走 python-mirror 直连端口。
    // 只显式传了 --npm-url/--pypi-url 且没有已记录主机时 host 为空，拼不出地址，不注入。
    let python_metadata_available = reg
        .data_dir()
        .join("python-mirror")
        .join("metadata")
        .join("python-downloads.template.json")
        .is_file();
    let (python_mirror_url, python_downloads_json_url) =
        if host.is_empty() || !reg.python_mirror_enabled() {
            (None, None)
        } else if entry_enabled {
            if python_metadata_available {
                (
                    None,
                    Some(format!(
                        "http://{host}:{entry_port}/metadata/python-downloads.json"
                    )),
                )
            } else {
                (Some(format!("http://{host}:{entry_port}/python")), None)
            }
        } else {
            (
                Some(format!("http://{host}:{}", reg.python_mirror_port())),
                None,
            )
        };
    let env_lines = build_env_lines_for(
        &npm_url,
        &pypi_url,
        &mode,
        ca_cert_path,
        python_mirror_url.as_deref(),
        python_downloads_json_url.as_deref(),
    );
    let mut env_block: Vec<String> = vec![
        "PACKAGES_REGISTRY_ENABLED=true".to_string(),
        format!("PACKAGES_REGISTRY_MODE={mode}"),
        format!("PACKAGES_REGISTRY_HOST={host}"),
        format!("PACKAGES_REGISTRY_NPM_URL={npm_url}"),
        format!("PACKAGES_REGISTRY_PYPI_INDEX_URL={pypi_url}"),
    ];
    if entry_enabled && !host.is_empty() {
        env_block.push(format!(
            "PACKAGES_REGISTRY_ENTRY_URL=http://{host}:{entry_port}"
        ));
    }
    if pypi_url.starts_with("http://")
        && let Some(h) = url_host(&pypi_url)
    {
        env_block.push(format!("PACKAGES_REGISTRY_PYPI_TRUSTED_HOST={h}"));
    }
    if let Some(ca) = ca_cert_path.filter(|s| !s.trim().is_empty()) {
        env_block.push(format!("PACKAGES_REGISTRY_CA_CERT_PATH={}", ca.trim()));
    }
    write_marked_env(&env_path, &env_block)?;
    let cfg_blocks = patch_rcoder_config(&rcoder_cfg, &env_lines, false)?;
    let mut compose_blocks = 0usize;
    for compose_path in &compose_paths {
        compose_blocks += patch_platform_compose(compose_path, &env_lines, false)?;
    }

    println!("{}", t!("pkg_registry.env.applied_title"));
    println!("  platform-dir: {}", platform_dir.display());
    println!(
        "{}",
        t!(
            "pkg_registry.env.applied_rcoder_config",
            path = rcoder_cfg.display(),
            count = cfg_blocks
        )
    );
    println!(
        "{}",
        t!(
            "pkg_registry.env.applied_compose_files",
            files = compose_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
            count = compose_blocks
        )
    );
    println!(
        "{}",
        t!(
            "pkg_registry.env.applied_mode_urls",
            mode = mode,
            npm_url = npm_url,
            pypi_url = pypi_url
        )
    );
    if let Some(ca) = ca_cert_path.filter(|s| !s.trim().is_empty()) {
        println!(
            "{}",
            t!("pkg_registry.env.applied_ca_cert", path = ca.trim())
        );
    }
    if entry_enabled && !host.is_empty() {
        println!(
            "{}",
            t!(
                "pkg_registry.env.applied_entry",
                url = format!("http://{host}:{entry_port}")
            )
        );
    }
    if entry_enabled && !host.is_empty() && reg.env_path().is_file() {
        let public_base_url = format!("http://{host}:{entry_port}");
        let base_changed =
            reg.registry_public_base_url().as_deref() != Some(public_base_url.as_str());
        match set_env_key(
            &reg.env_path(),
            "REGISTRY_PUBLIC_BASE_URL",
            &public_base_url,
        ) {
            Ok(()) if base_changed => println!("{}", t!("pkg_registry.env.registry_restart_hint")),
            Ok(()) => {}
            Err(e) => eprintln!(
                "{}",
                t!(
                    "pkg_registry.env.public_base_url_update_failed",
                    error = format!("{e:#}")
                )
            ),
        }
    }
    if let Some(url) = python_downloads_json_url.as_deref() {
        println!(
            "{}",
            t!("pkg_registry.env.applied_python_downloads_json", url = url)
        );
    } else if let Some(url) = python_mirror_url.as_deref() {
        println!(
            "{}",
            t!("pkg_registry.env.applied_python_mirror", url = url)
        );
    }
    println!(
        "{}",
        t!(
            "pkg_registry.env.applied_files",
            env = env_path.display(),
            rcoder = rcoder_cfg.display()
        )
    );
    println!(
        "{}",
        t!(
            "pkg_registry.env.applied_next_step",
            dir = platform_dir.display()
        )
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
        assert_eq!(names.len(), 11);
        assert!(names.contains(&"npm_config_registry"));
        assert!(names.contains(&"BUN_CONFIG_REGISTRY"));
        assert!(names.contains(&"PIP_DEFAULT_TIMEOUT"));
        assert!(names.contains(&"UV_HTTP_TIMEOUT"));
        let lines_on = build_env_lines("h", "online", 4873, 3141);
        let map: std::collections::HashMap<_, _> = lines_on.into_iter().collect();
        assert_eq!(
            map.get("npm_config_fetch_timeout").map(String::as_str),
            Some("120000")
        );
        // pip 只识别 PIP_DEFAULT_TIMEOUT（PIP_TIMEOUT 会被静默忽略）；
        // 在线值须不小于 devpi 回源超时，且旧键名不得回流。
        assert_eq!(
            map.get("PIP_DEFAULT_TIMEOUT").map(String::as_str),
            Some("180")
        );
        assert_eq!(map.get("PIP_RETRIES").map(String::as_str), Some("1"));
        assert_eq!(map.get("UV_HTTP_TIMEOUT").map(String::as_str), Some("180"));
        assert!(!map.contains_key("PIP_TIMEOUT"));
        let map_off: std::collections::HashMap<_, _> = lines.into_iter().collect();
        assert_eq!(
            map_off.get("PIP_DEFAULT_TIMEOUT").map(String::as_str),
            Some("15")
        );
        assert!(!map_off.contains_key("PIP_TIMEOUT"));
    }

    #[test]
    fn build_env_lines_https_omits_trusted_host_and_supports_ca() {
        let lines = build_env_lines_for(
            "https://npm.pkg.example.internal",
            "https://pypi.pkg.example.internal/root/pypi/+simple/",
            "offline",
            Some("/etc/ssl/certs/nuwax-corp-ca.pem"),
            None,
            None,
        );
        let map: std::collections::HashMap<_, _> = lines.iter().cloned().collect();
        assert!(!map.contains_key("PIP_TRUSTED_HOST"));
        assert!(!map.contains_key("UV_PYTHON_INSTALL_MIRROR"));
        assert_eq!(
            map.get("npm_config_registry").map(String::as_str),
            Some("https://npm.pkg.example.internal")
        );
        assert_eq!(
            map.get("BUN_CONFIG_REGISTRY").map(String::as_str),
            Some("https://npm.pkg.example.internal")
        );
        assert_eq!(
            map.get("PIP_INDEX_URL").map(String::as_str),
            Some("https://pypi.pkg.example.internal/root/pypi/+simple/")
        );
        assert_eq!(
            map.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
            Some("/etc/ssl/certs/nuwax-corp-ca.pem")
        );
        assert_eq!(
            map.get("PIP_CERT").map(String::as_str),
            Some("/etc/ssl/certs/nuwax-corp-ca.pem")
        );
        assert_eq!(
            map.get("SSL_CERT_FILE").map(String::as_str),
            Some("/etc/ssl/certs/nuwax-corp-ca.pem")
        );
        assert_eq!(map.get("UV_NATIVE_TLS").map(String::as_str), Some("1"));
    }

    #[test]
    fn build_env_lines_http_with_port_strips_trusted_host() {
        let lines = build_env_lines_for(
            "http://10.0.0.5:4873",
            "http://pypi.internal:3141/root/pypi/+simple/",
            "online",
            None,
            Some(" http://10.0.0.5:3142 "),
            None,
        );
        let map: std::collections::HashMap<_, _> = lines.iter().cloned().collect();
        // Python 解释器镜像地址去空白后注入；空白地址不注入
        assert_eq!(
            map.get("UV_PYTHON_INSTALL_MIRROR").map(String::as_str),
            Some("http://10.0.0.5:3142")
        );
        assert!(
            !build_env_lines_for(
                "http://a:4873",
                "http://a:3141/x/",
                "online",
                None,
                Some("   "),
                None
            )
            .iter()
            .any(|(k, _)| *k == "UV_PYTHON_INSTALL_MIRROR")
        );
        // 有 uv 下载元数据时只注入 UV_PYTHON_DOWNLOADS_JSON_URL，不与 UV_PYTHON_INSTALL_MIRROR 同时出现
        let with_meta = build_env_lines_for(
            "http://a:4873",
            "http://a:3141/x/",
            "online",
            None,
            Some("http://a:31820/python"),
            Some(" http://a:31820/metadata/python-downloads.json "),
        );
        let meta_map: std::collections::HashMap<_, _> = with_meta.iter().cloned().collect();
        assert_eq!(
            meta_map
                .get("UV_PYTHON_DOWNLOADS_JSON_URL")
                .map(String::as_str),
            Some("http://a:31820/metadata/python-downloads.json")
        );
        assert!(!meta_map.contains_key("UV_PYTHON_INSTALL_MIRROR"));
        assert_eq!(
            map.get("PIP_TRUSTED_HOST").map(String::as_str),
            Some("pypi.internal")
        );
        assert_eq!(
            map.get("npm_config_fetch_timeout").map(String::as_str),
            Some("120000")
        );
    }

    #[test]
    fn url_validation_and_host_extraction() {
        assert!(valid_http_url("https://npm.pkg.example.internal", "x").is_ok());
        assert!(valid_http_url("http://10.0.0.5:4873", "x").is_ok());
        assert!(valid_http_url("ftp://x", "x").is_err());
        assert!(valid_http_url("https://bad host", "x").is_err());
        assert!(valid_http_url("https://", "x").is_err());
        assert!(valid_http_url("http://:3141/root", "x").is_err());
        assert!(valid_http_url("http://[::1]:3141/root", "x").is_ok());
        assert_eq!(url_host("http://[::1]:3141/root").as_deref(), Some("[::1]"));
        assert_eq!(
            url_host("https://pypi.pkg.example.internal/root/pypi/+simple/").as_deref(),
            Some("pypi.pkg.example.internal")
        );
        assert_eq!(
            url_host("http://pypi.internal:3141/root/pypi/+simple/").as_deref(),
            Some("pypi.internal")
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

    #[test]
    fn patch_rcoder_config_replaces_existing_defaults_and_restores() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-env-cfg2-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let cfg = tmp.join("config.yml");
        let original = "docker_config:\n  services:\n    a:\n      environment:\n        npm_config_registry: \"https://registry.npmmirror.com\"\n        PIP_INDEX_URL: \"https://mirrors.cloud.tencent.com/pypi/simple\"\n        A: \"1\"\n";
        fs::write(&cfg, original).unwrap();
        let env = build_env_lines("10.0.0.5", "online", 4873, 3141);
        let n = patch_rcoder_config(&cfg, &env, false).unwrap();
        assert_eq!(n, 1);
        let out = fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            out.lines()
                .filter(|l| !l.trim_start().starts_with('#') && l.contains("npm_config_registry"))
                .count(),
            1
        );
        assert!(out.contains("http://10.0.0.5:4873"));
        assert!(out.contains(ORIG_PREFIX));
        patch_rcoder_config(&cfg, &[], true).unwrap();
        assert_eq!(fs::read_to_string(&cfg).unwrap(), original);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn patch_platform_compose_replaces_existing_defaults_and_restores() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-env-compose-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let compose = tmp.join("docker-compose.yml");
        let original = "services:\n  rcoder:\n    image: rcoder:latest\n    environment:\n      - npm_config_registry=https://registry.npmmirror.com\n      - TZ=Asia/Shanghai\n    volumes:\n      - ./x:/y\n";
        fs::write(&compose, original).unwrap();
        let env = build_env_lines("10.0.0.5", "online", 4873, 3141);
        let n = patch_platform_compose(&compose, &env, false).unwrap();
        assert_eq!(n, 1);
        let out = fs::read_to_string(&compose).unwrap();
        assert_eq!(
            out.lines()
                .filter(|l| !l.trim_start().starts_with('#') && l.contains("npm_config_registry"))
                .count(),
            1
        );
        assert!(out.contains("      - npm_config_registry=http://10.0.0.5:4873"));
        patch_platform_compose(&compose, &[], true).unwrap();
        assert_eq!(fs::read_to_string(&compose).unwrap(), original);
        let _ = fs::remove_dir_all(&tmp);
    }

    /// 未被注释、且以 `KEY:` 或 `KEY=`（列表项 `- KEY=` 亦可）开头的行。
    fn active_lines_with_key<'a>(out: &'a str, key: &str) -> Vec<&'a str> {
        out.lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter(|l| {
                let t = l.trim_start().trim_start_matches("- ").trim();
                t.starts_with(key) && t[key.len()..].starts_with([':', '='])
            })
            .collect()
    }

    /// 托管块内以备份形式存在的行（`#@orig` + 原文）。
    fn backed_up_lines_with<'a>(out: &'a str, needle: &str) -> Vec<&'a str> {
        out.lines()
            .filter(|l| l.contains(ORIG_PREFIX) && l.contains(needle))
            .collect()
    }

    /// 按内容比较两段文本（`env --remove` 把恢复的原值放回 environment 段开头，
    /// 位置与原来不同，但环境项没有顺序语义）。
    fn sorted_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
        let mut v: Vec<&str> = lines.filter(|l| !l.trim_start().starts_with('#')).collect();
        v.sort_unstable();
        v
    }

    #[test]
    fn patch_rcoder_config_neutralises_legacy_pip_timeout() {
        let tmp =
            std::env::temp_dir().join(format!("pkgreg-env-legacy-cfg-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let cfg = tmp.join("config.yml");
        // 旧模板（如 0.0.147 包）自带的键：位于托管块之外
        let original = "docker_config:\n  services:\n    a:\n      environment:\n        TZ: \"Asia/Shanghai\"\n        PIP_TIMEOUT: \"180\"\n        OTHER: \"x\"\n";
        fs::write(&cfg, original).unwrap();
        let env = build_env_lines("10.0.0.5", "online", 4873, 3141);
        assert_eq!(patch_rcoder_config(&cfg, &env, false).unwrap(), 1);
        let out = fs::read_to_string(&cfg).unwrap();
        // 旧键不再生效，只作为备份留在托管块内；接管它的正是取而代之的新键
        assert!(active_lines_with_key(&out, "PIP_TIMEOUT").is_empty());
        assert_eq!(backed_up_lines_with(&out, "PIP_TIMEOUT: \"180\"").len(), 1);
        assert_eq!(active_lines_with_key(&out, "PIP_DEFAULT_TIMEOUT").len(), 1);
        // 无关键不受影响
        assert_eq!(active_lines_with_key(&out, "TZ").len(), 1);
        assert_eq!(active_lines_with_key(&out, "OTHER").len(), 1);
        // 重复注入不叠加
        assert_eq!(patch_rcoder_config(&cfg, &env, false).unwrap(), 1);
        assert_eq!(fs::read_to_string(&cfg).unwrap(), out);
        // 移除托管块后旧键作为原值恢复，其余内容不变
        patch_rcoder_config(&cfg, &[], true).unwrap();
        let after = fs::read_to_string(&cfg).unwrap();
        assert_eq!(count_marked_blocks(&after), 0);
        assert_eq!(
            active_lines_with_key(&after, "PIP_TIMEOUT"),
            vec!["        PIP_TIMEOUT: \"180\""]
        );
        assert_eq!(sorted_lines(after.lines()), sorted_lines(original.lines()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn patch_platform_compose_neutralises_legacy_pip_timeout() {
        let tmp = std::env::temp_dir().join(format!(
            "pkgreg-env-legacy-compose-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let compose = tmp.join("docker-compose.yml");
        let original = "services:\n  rcoder:\n    image: rcoder:latest\n    environment:\n      - TZ=Asia/Shanghai\n      - PIP_TIMEOUT=180\n      - OTHER=x\n";
        fs::write(&compose, original).unwrap();
        let env = build_env_lines("10.0.0.5", "online", 4873, 3141);
        assert_eq!(patch_platform_compose(&compose, &env, false).unwrap(), 1);
        let out = fs::read_to_string(&compose).unwrap();
        assert!(active_lines_with_key(&out, "PIP_TIMEOUT").is_empty());
        assert_eq!(backed_up_lines_with(&out, "- PIP_TIMEOUT=180").len(), 1);
        assert_eq!(active_lines_with_key(&out, "PIP_DEFAULT_TIMEOUT").len(), 1);
        assert_eq!(active_lines_with_key(&out, "TZ").len(), 1);
        assert_eq!(active_lines_with_key(&out, "OTHER").len(), 1);
        // 重复注入不叠加
        assert_eq!(patch_platform_compose(&compose, &env, false).unwrap(), 1);
        assert_eq!(fs::read_to_string(&compose).unwrap(), out);
        // 移除托管块后旧键作为原值恢复，其余内容不变
        patch_platform_compose(&compose, &[], true).unwrap();
        let after = fs::read_to_string(&compose).unwrap();
        assert_eq!(count_marked_blocks(&after), 0);
        assert_eq!(
            active_lines_with_key(&after, "PIP_TIMEOUT"),
            vec!["      - PIP_TIMEOUT=180"]
        );
        assert_eq!(sorted_lines(after.lines()), sorted_lines(original.lines()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn set_env_key_matches_trimmed_keys_and_appends_missing() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-env-set-key-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let env = tmp.join(".env.offline");
        fs::write(
            &env,
            "# keep comment\nREGISTRY_MODE=offline\n  REGISTRY_PUBLIC_BASE_URL = old-value\n",
        )
        .unwrap();
        set_env_key(&env, "REGISTRY_PUBLIC_BASE_URL", "http://10.0.0.5:31820").unwrap();
        let out = fs::read_to_string(&env).unwrap();
        assert_eq!(out.matches("REGISTRY_PUBLIC_BASE_URL=").count(), 1, "{out}");
        assert!(out.contains("REGISTRY_PUBLIC_BASE_URL=http://10.0.0.5:31820\n"));
        assert!(out.contains("# keep comment\n"));
        assert!(out.contains("REGISTRY_MODE=offline\n"));

        set_env_key(&env, "REGISTRY_SOFTWARE_VERSION", "0.1.542").unwrap();
        let out = fs::read_to_string(&env).unwrap();
        assert!(out.ends_with("REGISTRY_SOFTWARE_VERSION=0.1.542\n"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn superseded_keys_cover_mutually_exclusive_python_mirror_vars() {
        assert!(SUPERSEDED_KEYS.contains(&"UV_PYTHON_INSTALL_MIRROR"));
        assert!(SUPERSEDED_KEYS.contains(&"UV_PYTHON_DOWNLOADS_JSON_URL"));
    }

    #[test]
    fn resolve_platform_paths_supports_test_and_rcoder_variants() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-env-paths-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(tmp.join("config/rcoder")).unwrap();
        fs::write(tmp.join("config/rcoder/config.yml"), "x: 1\n").unwrap();
        fs::write(tmp.join("docker-compose.yml"), "services: {}\n").unwrap();
        fs::write(tmp.join("docker-compose-test.yml"), "services: {}\n").unwrap();
        assert_eq!(
            resolve_rcoder_config(&tmp, None).unwrap(),
            tmp.join("config/rcoder/config.yml")
        );
        let composes = resolve_compose_files(&tmp, &[]).unwrap();
        assert_eq!(composes.len(), 2);
        assert!(composes.contains(&tmp.join("docker-compose.yml")));
        assert!(composes.contains(&tmp.join("docker-compose-test.yml")));

        let tmp2 = std::env::temp_dir().join(format!("pkgreg-env-paths2-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(tmp2.join("rcoder")).unwrap();
        fs::write(tmp2.join("rcoder/config.yml"), "x: 1\n").unwrap();
        fs::write(tmp2.join("docker-compose.yml"), "services: {}\n").unwrap();
        assert_eq!(
            resolve_rcoder_config(&tmp2, None).unwrap(),
            tmp2.join("rcoder/config.yml")
        );
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::remove_dir_all(&tmp2);
    }
}
