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
use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

use crate::cli::PkgRegistryCommand;
use crate::commands::pkg_registry_env::{detect_host_ip, run_env};
use crate::docker_service::pkg_registry::PkgRegistry;
use crate::utils::pkg_registry_bundle as bundle;
use rust_i18n::t;

/// 命令入口
pub async fn run_pkg_registry(cmd: PkgRegistryCommand) -> Result<()> {
    ensure_supported_platform()?;
    match cmd {
        PkgRegistryCommand::Install {
            package,
            data,
            mode,
            verdaccio_port,
            devpi_port,
            password,
            force,
            allow_arch_mismatch,
            ingress,
            npm_host,
            pypi_host,
            tls_cert,
            tls_key,
            tls_mode,
            acme_dns_provider,
            acme_dns_service_url,
            cert_domains,
            http_port,
            https_port,
        } => {
            let ingress_opts = IngressOptions {
                mode: ingress,
                npm_host,
                pypi_host,
                tls_cert,
                tls_key,
                tls_mode,
                acme_dns_provider,
                acme_dns_service_url,
                cert_domains,
                http_port,
                https_port,
            };
            install(
                &package,
                data.as_deref(),
                mode.as_deref(),
                verdaccio_port,
                devpi_port,
                password.as_deref(),
                force,
                allow_arch_mismatch,
                &ingress_opts,
            )
            .await
        }
        PkgRegistryCommand::Update {
            package,
            allow_arch_mismatch,
        } => update_package(&package, allow_arch_mismatch).await,
        PkgRegistryCommand::UpdateData {
            bundle,
            keep_backups,
            allow_arch_mismatch,
        } => update_data(&bundle, keep_backups, allow_arch_mismatch).await,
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
        PkgRegistryCommand::Doctor => doctor().await,
        PkgRegistryCommand::Env {
            apply,
            remove,
            status,
            platform_dir,
            host,
            npm_url,
            pypi_url,
            ca_cert_path,
            compose_files,
            rcoder_config,
        } => run_env(
            apply,
            remove,
            status,
            &platform_dir,
            host.as_deref(),
            npm_url.as_deref(),
            pypi_url.as_deref(),
            ca_cert_path.as_deref(),
            &compose_files,
            rcoder_config.as_deref(),
        ),
    }
}

/// Windows 显式拒绝（§18.4 ⑥）
#[cfg(windows)]
fn ensure_supported_platform() -> Result<()> {
    bail!("{}", t!("pkg_registry.cmd.unsupported_platform"))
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
            "{}",
            t!(
                "pkg_registry.cmd.not_writable",
                path = path.display(),
                err = e
            )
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

fn random_password() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn check_bundle_arch(manifest: &bundle::BundleManifest, allow_mismatch: bool) -> Result<()> {
    let arch = manifest.arch.trim();
    if arch.is_empty() {
        return Ok(());
    }
    let host = host_arch();
    if arch != host {
        if allow_mismatch {
            warn!(
                "{}",
                t!(
                    "pkg_registry.cmd.arch_mismatch_warn",
                    arch = arch,
                    host = host
                )
            );
            return Ok(());
        }
        bail!(
            "{}",
            t!("pkg_registry.cmd.arch_mismatch", arch = arch, host = host)
        );
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
struct IngressOptions {
    mode: Option<String>,
    npm_host: Option<String>,
    pypi_host: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    tls_mode: Option<String>,
    acme_dns_provider: Option<String>,
    acme_dns_service_url: Option<String>,
    cert_domains: Option<String>,
    http_port: Option<u16>,
    https_port: Option<u16>,
}

#[derive(Debug, Default, Clone)]
struct IngressPlan {
    mode: String,
    npm_host: Option<String>,
    pypi_host: Option<String>,
    cert_domains: Option<String>,
    pypi_public_url: Option<String>,
    http_port: Option<u16>,
    https_port: Option<u16>,
    image_tag: Option<String>,
    tls_src: Option<(PathBuf, PathBuf)>,
    auto_generate_tls: bool,
    pingap_tls_mode: String,
    config_keep: bool,
    acme_dns_provider: Option<String>,
    acme_dns_service_url: Option<String>,
}

/// 合法主机名（字母数字、点、连字符；不允许空白/斜杠/冒号）
fn valid_public_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// 合法证书域名（允许最左侧通配符 `*.`）
fn valid_cert_domain(host: &str) -> bool {
    if let Some(rest) = host.strip_prefix("*.") {
        !rest.starts_with('.') && valid_public_host(rest)
    } else {
        valid_public_host(host)
    }
}

/// 解析逗号分隔的证书域名列表（去空白、去重；空列表/非法域名报错）
fn parse_cert_domains(raw: &str) -> Result<Vec<String>> {
    let mut domains: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let domain = part.trim();
        if domain.is_empty() {
            bail!(
                "{}",
                t!("pkg_registry.cmd.cert_domains_empty_item", raw = raw)
            );
        }
        if !valid_cert_domain(domain) {
            bail!(
                "{}",
                t!("pkg_registry.cmd.cert_domains_invalid", domain = domain)
            );
        }
        if !domains.iter().any(|d| d == domain) {
            domains.push(domain.to_string());
        }
    }
    if domains.is_empty() {
        bail!("{}", t!("pkg_registry.cmd.cert_domains_required"));
    }
    Ok(domains)
}

/// 从证书 SAN 列表匹配域名/通配符（大小写不敏感；通配符只匹配一级标签）
fn san_matches(pattern: &str, domain: &str) -> bool {
    let pattern = pattern.trim().to_ascii_lowercase();
    let domain = domain.trim().to_ascii_lowercase();
    if pattern == domain {
        return true;
    }
    if let Some(suffix) = pattern.strip_prefix("*.") {
        domain.strip_suffix(suffix).is_some_and(|prefix| {
            prefix.ends_with('.') && prefix.len() > 1 && !prefix[..prefix.len() - 1].contains('.')
        })
    } else {
        false
    }
}

/// 读取证书 SAN（DNS/IP），解析失败返回错误；无 openssl 时返回 None 表示跳过检查
fn cert_san_entries(cert: &Path) -> Result<Option<Vec<String>>> {
    if !openssl_available() {
        return Ok(None);
    }
    let output = Command::new("openssl")
        .args(["x509", "-in"])
        .arg(cert)
        .args(["-noout", "-text"])
        .output()
        .with_context(|| {
            t!(
                "pkg_registry.cmd.read_cert_san_failed",
                path = cert.display()
            )
        })?;
    if !output.status.success() {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.parse_cert_failed",
                path = cert.display(),
                error = String::from_utf8_lossy(&output.stderr).trim()
            )
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    let mut in_san = false;
    for line in text.lines() {
        if line.contains("X509v3 Subject Alternative Name") {
            in_san = true;
            continue;
        }
        if !in_san {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !entries.is_empty() {
                break;
            }
            continue;
        }
        if trimmed.ends_with(':') && !trimmed.contains("DNS:") && !trimmed.contains("IP Address:") {
            break;
        }
        for part in trimmed.split(',') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("DNS:") {
                entries.push(format!("DNS:{}", v.trim().to_ascii_lowercase()));
            } else if let Some(v) = part.strip_prefix("IP Address:")
                && let Ok(ip) = v.trim().parse::<std::net::IpAddr>()
            {
                entries.push(format!("IP:{ip}"));
            }
        }
    }
    Ok(Some(entries))
}

/// 证书 SAN 是否覆盖全部域名（无 openssl 时跳过校验视为覆盖）
fn cert_covers_domains(cert: &Path, domains: &[String]) -> Result<bool> {
    let Some(entries) = cert_san_entries(cert)? else {
        return Ok(true);
    };
    for domain in domains {
        if let Ok(ip) = domain.parse::<std::net::IpAddr>() {
            let wanted = format!("IP:{ip}");
            if !entries.iter().any(|e| e == &wanted) {
                return Ok(false);
            }
        } else {
            let matched = entries.iter().any(|e| {
                e.strip_prefix("DNS:")
                    .is_some_and(|pattern| san_matches(pattern, domain))
            });
            if !matched {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

type FileSnapshot = Vec<(PathBuf, Option<PathBuf>, Option<u32>)>;

/// 备份指定文件（存在则复制到 backup_dir，不存在则记录 None），用于失败回滚
fn snapshot_config_files(paths: &[PathBuf], backup_dir: &Path) -> Result<FileSnapshot> {
    fs::create_dir_all(backup_dir).with_context(|| {
        t!(
            "pkg_registry.cmd.create_rollback_dir_failed",
            path = backup_dir.display()
        )
    })?;
    let mut snap = Vec::with_capacity(paths.len());
    for (idx, path) in paths.iter().enumerate() {
        if path.is_file() {
            let backup = backup_dir.join(format!("{idx}"));
            fs::copy(path, &backup).with_context(|| {
                t!(
                    "pkg_registry.cmd.backup_config_failed",
                    from = path.display(),
                    to = backup.display()
                )
            })?;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                fs::metadata(path)
                    .ok()
                    .map(|m| m.permissions().mode() & 0o777)
            };
            #[cfg(not(unix))]
            let mode = None;
            snap.push((path.clone(), Some(backup), mode));
        } else {
            snap.push((path.clone(), None, None));
        }
    }
    Ok(snap)
}

/// 恢复 snapshot_config_files 记录的文件；原先不存在的文件会被删除
fn restore_config_files(snap: &FileSnapshot) {
    for (target, backup, mode) in snap {
        match backup {
            Some(backup) => {
                if let Some(parent) = target.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Err(e) = fs::copy(backup, target) {
                    warn!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.rollback_file_failed",
                            path = target.display(),
                            error = format!("{e:#}")
                        )
                    );
                    continue;
                }
                #[cfg(unix)]
                if let Some(mode) = mode {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(target, fs::Permissions::from_mode(*mode));
                }
                #[cfg(not(unix))]
                let _ = mode;
            }
            None => {
                if target.exists() {
                    let _ = fs::remove_file(target);
                }
            }
        }
    }
}

/// 找 manifest 中 Pingap 入口镜像
fn manifest_pingap_image(manifest: &bundle::BundleManifest) -> Option<&bundle::BundleImage> {
    manifest.images.iter().find(|i| {
        i.image
            .rsplit('/')
            .next()
            .unwrap_or(&i.image)
            .starts_with("pingap")
    })
}

fn image_tag(image: &str) -> Option<String> {
    let last = image.rsplit('/').next().unwrap_or(image);
    last.split_once(':')
        .map(|(_, tag)| tag.to_string())
        .filter(|tag| !tag.is_empty() && !tag.contains('@'))
}

/// 校验证书/私钥文件存在且可配对（有 openssl 时做公钥一致性校验）
fn validate_tls_pair(cert: &Path, key: &Path) -> Result<()> {
    let cert_meta = fs::metadata(cert)
        .with_context(|| t!("pkg_registry.cmd.cert_not_readable", path = cert.display()))?;
    let key_meta = fs::metadata(key)
        .with_context(|| t!("pkg_registry.cmd.key_not_readable", path = key.display()))?;
    if cert_meta.len() == 0 || key_meta.len() == 0 {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.tls_file_empty",
                cert = cert.display(),
                key = key.display()
            )
        );
    }
    let openssl_ok = Command::new("openssl")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !openssl_ok {
        return Ok(());
    }
    let cert_pub = Command::new("openssl")
        .args(["x509", "-in"])
        .arg(cert)
        .args(["-noout", "-pubkey"])
        .output()
        .context(t!("pkg_registry.cmd.openssl_cert_failed"))?;
    if !cert_pub.status.success() {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.cert_unparsable",
                path = cert.display(),
                error = String::from_utf8_lossy(&cert_pub.stderr)
            )
        );
    }
    let key_pub = Command::new("openssl")
        .args(["pkey", "-in"])
        .arg(key)
        .arg("-pubout")
        .output()
        .context(t!("pkg_registry.cmd.openssl_key_failed"))?;
    if !key_pub.status.success() {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.key_unparsable",
                path = key.display(),
                error = String::from_utf8_lossy(&key_pub.stderr)
            )
        );
    }
    if cert_pub.stdout.trim_ascii() != key_pub.stdout.trim_ascii() {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.tls_pair_mismatch",
                cert = cert.display(),
                key = key.display()
            )
        );
    }
    Ok(())
}

fn openssl_available() -> bool {
    Command::new("openssl")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn run_openssl(args: &[&str], what: &str) -> Result<()> {
    let output = Command::new("openssl")
        .args(args)
        .output()
        .with_context(|| t!("pkg_registry.cmd.openssl_run_failed", what = what))?;
    if !output.status.success() {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.openssl_step_failed",
                what = what,
                error = String::from_utf8_lossy(&output.stderr).trim()
            )
        );
    }
    Ok(())
}

/// 自动生成内部根 CA 与覆盖指定域名列表的服务器证书（写入 <root>/certs/：
/// ca.crt/ca.key、tls.crt/tls.key）。仅用于 --tls-mode auto。
fn generate_self_signed_tls(root: &Path, domains: &[String]) -> Result<()> {
    if !openssl_available() {
        bail!("{}", t!("pkg_registry.cmd.tls_auto_needs_openssl"));
    }
    let dir = root.join("certs");
    fs::create_dir_all(&dir).with_context(|| {
        t!(
            "pkg_registry.cmd.create_certs_dir_failed",
            path = dir.display()
        )
    })?;
    let tmp = root.join(format!(".tls-gen-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&tmp)?;
    let result: Result<()> = (|| {
        let ca_cnf = tmp.join("ca.cnf");
        fs::write(
            &ca_cnf,
            "[req]\ndistinguished_name=dn\nx509_extensions=v3_ca\nprompt=no\n[dn]\nCN=Nuwax Package Registry Root CA\n[v3_ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always,issuer\n",
        )?;
        let cn = domains
            .first()
            .context(t!("pkg_registry.cmd.internal_tls_missing_domains"))?;
        let san = domains
            .iter()
            .map(|d| {
                if d.parse::<std::net::IpAddr>().is_ok() {
                    format!("IP:{d}")
                } else {
                    format!("DNS:{d}")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        let req_cnf = tmp.join("req.cnf");
        fs::write(
            &req_cnf,
            format!("[req]\ndistinguished_name=dn\nprompt=no\n[dn]\nCN={cn}\n"),
        )?;
        let ext_cnf = tmp.join("ext.cnf");
        fs::write(
            &ext_cnf,
            format!(
                "[v3_req]\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName={san}\n"
            ),
        )?;
        let ca_crt = tmp.join("ca.crt");
        let ca_key = tmp.join("ca.key");
        let tls_crt = tmp.join("tls.crt");
        let tls_key = tmp.join("tls.key");
        let tls_csr = tmp.join("tls.csr");
        run_openssl(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:4096",
                "-nodes",
                "-days",
                "3650",
                "-config",
                ca_cnf.to_str().unwrap_or_default(),
                "-keyout",
                ca_key.to_str().unwrap_or_default(),
                "-out",
                ca_crt.to_str().unwrap_or_default(),
            ],
            &t!("pkg_registry.cmd.tls_step_root_ca"),
        )?;
        run_openssl(
            &[
                "req",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-config",
                req_cnf.to_str().unwrap_or_default(),
                "-keyout",
                tls_key.to_str().unwrap_or_default(),
                "-out",
                tls_csr.to_str().unwrap_or_default(),
            ],
            &t!("pkg_registry.cmd.tls_step_csr"),
        )?;
        run_openssl(
            &[
                "x509",
                "-req",
                "-in",
                tls_csr.to_str().unwrap_or_default(),
                "-CA",
                ca_crt.to_str().unwrap_or_default(),
                "-CAkey",
                ca_key.to_str().unwrap_or_default(),
                "-CAcreateserial",
                "-days",
                "825",
                "-out",
                tls_crt.to_str().unwrap_or_default(),
                "-extfile",
                ext_cnf.to_str().unwrap_or_default(),
                "-extensions",
                "v3_req",
            ],
            &t!("pkg_registry.cmd.tls_step_sign"),
        )?;
        run_openssl(
            &[
                "verify",
                "-CAfile",
                ca_crt.to_str().unwrap_or_default(),
                tls_crt.to_str().unwrap_or_default(),
            ],
            &t!("pkg_registry.cmd.tls_step_verify"),
        )?;
        validate_tls_pair(&tls_crt, &tls_key)?;
        fs::copy(&ca_crt, dir.join("ca.crt"))?;
        fs::copy(&ca_key, dir.join("ca.key"))?;
        fs::copy(&tls_crt, dir.join("tls.crt"))?;
        fs::copy(&tls_key, dir.join("tls.key"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for (name, mode) in [
                ("ca.crt", 0o644),
                ("ca.key", 0o600),
                ("tls.crt", 0o644),
                ("tls.key", 0o600),
            ] {
                let _ = fs::set_permissions(dir.join(name), fs::Permissions::from_mode(mode));
            }
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

fn copy_cert_files(root: &Path, cert: &Path, key: &Path) -> Result<()> {
    let dir = root.join("certs");
    fs::create_dir_all(&dir).with_context(|| {
        t!(
            "pkg_registry.cmd.create_certs_dir_failed",
            path = dir.display()
        )
    })?;
    let dst_cert = dir.join("tls.crt");
    let dst_key = dir.join("tls.key");
    let same_file = |a: &Path, b: &Path| {
        fs::canonicalize(a)
            .ok()
            .is_some_and(|a| fs::canonicalize(b).ok().is_some_and(|b| a == b))
    };
    if !same_file(cert, &dst_cert) {
        fs::copy(cert, &dst_cert).with_context(|| {
            t!(
                "pkg_registry.cmd.copy_cert_failed",
                from = cert.display(),
                to = dst_cert.display()
            )
        })?;
    }
    if !same_file(key, &dst_key) {
        fs::copy(key, &dst_key).with_context(|| {
            t!(
                "pkg_registry.cmd.copy_key_failed",
                from = key.display(),
                to = dst_key.display()
            )
        })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dst_cert, fs::Permissions::from_mode(0o644));
        let _ = fs::set_permissions(&dst_key, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 解析并校验安装期 ingress 参数（纯预检，不产生副作用）
fn resolve_install_ingress(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    opts: &IngressOptions,
    existing: &HashMap<String, String>,
) -> Result<IngressPlan> {
    let mode = opts
        .mode
        .clone()
        .or_else(|| existing.get("REGISTRY_INGRESS").cloned())
        .unwrap_or_else(|| "none".to_string());
    if mode != "none" && mode != "pingap" {
        bail!("{}", t!("pkg_registry.cmd.invalid_ingress", mode = mode));
    }
    if mode != "pingap" {
        return Ok(IngressPlan {
            mode,
            ..Default::default()
        });
    }
    let npm_host = opts
        .npm_host
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            existing
                .get("NPM_PUBLIC_HOST")
                .filter(|s| !s.is_empty())
                .cloned()
        })
        .context(t!("pkg_registry.cmd.ingress_needs_npm_host"))?;
    let pypi_host = opts
        .pypi_host
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            existing
                .get("PYPI_PUBLIC_HOST")
                .filter(|s| !s.is_empty())
                .cloned()
        })
        .context(t!("pkg_registry.cmd.ingress_needs_pypi_host"))?;
    let npm_host = npm_host.trim().to_string();
    let pypi_host = pypi_host.trim().to_string();
    if !valid_public_host(&npm_host) {
        bail!(
            "{}",
            t!("pkg_registry.cmd.invalid_npm_host", host = npm_host)
        );
    }
    if !valid_public_host(&pypi_host) {
        bail!(
            "{}",
            t!("pkg_registry.cmd.invalid_pypi_host", host = pypi_host)
        );
    }
    if npm_host == pypi_host {
        bail!("{}", t!("pkg_registry.cmd.hosts_must_differ"));
    }
    let pingap_img =
        manifest_pingap_image(manifest).context(t!("pkg_registry.cmd.bundle_has_no_pingap"))?;
    let image_tag = image_tag(&pingap_img.image);
    if opts.tls_cert.is_some() != opts.tls_key.is_some() {
        bail!("{}", t!("pkg_registry.cmd.tls_pair_required"));
    }
    let has_cert_args = opts.tls_cert.is_some() && opts.tls_key.is_some();
    let requested_mode = opts
        .tls_mode
        .clone()
        .or_else(|| {
            existing
                .get("PINGAP_TLS_MODE")
                .filter(|s| !s.is_empty())
                .cloned()
        })
        .unwrap_or_else(|| {
            if has_cert_args {
                "manual".to_string()
            } else {
                "auto".to_string()
            }
        });
    if !matches!(
        requested_mode.as_str(),
        "manual" | "auto" | "static" | "acme-http" | "acme-dns"
    ) {
        bail!("{}", t!("pkg_registry.cmd.invalid_tls_mode"));
    }
    let acme_http = requested_mode == "acme-http";
    let acme_dns = requested_mode == "acme-dns";
    let is_acme = acme_http || acme_dns;
    if is_acme && has_cert_args {
        bail!("{}", t!("pkg_registry.cmd.acme_with_cert"));
    }
    if !is_acme && has_cert_args && requested_mode == "auto" {
        bail!("{}", t!("pkg_registry.cmd.auto_with_cert"));
    }
    let existing_cert = reg.root().join("certs").join("tls.crt");
    let existing_key = reg.root().join("certs").join("tls.key");
    let cert_domains_raw = if let Some(raw) = opts.cert_domains.as_deref() {
        parse_cert_domains(raw)?.join(",")
    } else if opts.npm_host.is_some() || opts.pypi_host.is_some() {
        format!("{npm_host},{pypi_host}")
    } else if let Some(existing_domains) = existing
        .get("PINGAP_CERT_DOMAINS")
        .filter(|s| !s.trim().is_empty())
    {
        parse_cert_domains(existing_domains)?.join(",")
    } else {
        format!("{npm_host},{pypi_host}")
    };
    let cert_domains_list = parse_cert_domains(&cert_domains_raw)?;
    if acme_http && cert_domains_list.iter().any(|d| d.starts_with("*.")) {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.acme_http_wildcard",
                domains = cert_domains_list.join(",")
            )
        );
    }
    let http_port = match opts.http_port {
        Some(p) => Some(p),
        None => existing
            .get("PINGAP_HTTP_PORT")
            .and_then(|v| v.parse().ok()),
    };
    let https_port = match opts.https_port {
        Some(p) => Some(p),
        None => existing
            .get("PINGAP_HTTPS_PORT")
            .and_then(|v| v.parse().ok()),
    };
    if let Some(p) = https_port
        && p == 0
    {
        bail!("{}", t!("pkg_registry.cmd.https_port_zero"));
    }
    let pypi_public_url = match https_port {
        Some(p) if p != 443 => format!("https://{pypi_host}:{p}"),
        _ => format!("https://{pypi_host}"),
    };
    let mut tls_src = None;
    let mut auto_generate_tls = false;
    let mut acme_dns_provider = None;
    let mut acme_dns_service_url = None;
    if is_acme {
        if acme_dns {
            let provider = opts
                .acme_dns_provider
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    existing
                        .get("PINGAP_ACME_DNS_PROVIDER")
                        .filter(|s| !s.is_empty())
                        .cloned()
                })
                .context(t!("pkg_registry.cmd.acme_dns_needs_provider"))?;
            let provider = provider.trim().to_string();
            if !matches!(
                provider.as_str(),
                "ali" | "cf" | "huawei" | "tencent" | "webhook"
            ) {
                bail!(
                    "{}",
                    t!(
                        "pkg_registry.cmd.unsupported_acme_provider",
                        provider = provider
                    )
                );
            }
            let service_url = opts
                .acme_dns_service_url
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    existing
                        .get("PINGAP_ACME_DNS_SERVICE_URL")
                        .filter(|s| !s.is_empty())
                        .cloned()
                })
                .context(t!("pkg_registry.cmd.acme_dns_needs_service_url"))?;
            let service_url = service_url.trim().to_string();
            if service_url
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            {
                bail!("{}", t!("pkg_registry.cmd.acme_service_url_whitespace"));
            }
            acme_dns_provider = Some(provider);
            acme_dns_service_url = Some(service_url);
        }
    } else if has_cert_args {
        let (Some(c), Some(k)) = (opts.tls_cert.as_ref(), opts.tls_key.as_ref()) else {
            bail!("{}", t!("pkg_registry.cmd.tls_pair_required"));
        };
        validate_tls_pair(c, k)?;
        if !cert_covers_domains(c, &cert_domains_list)? {
            bail!(
                "{}",
                t!(
                    "pkg_registry.cmd.cert_san_not_covering",
                    domains = cert_domains_list.join(",")
                )
            );
        }
        tls_src = Some((c.clone(), k.clone()));
    } else if requested_mode == "manual" || requested_mode == "static" {
        validate_tls_pair(&existing_cert, &existing_key)
            .with_context(|| t!("pkg_registry.cmd.manual_needs_cert"))?;
        if !cert_covers_domains(&existing_cert, &cert_domains_list)? {
            bail!(
                "{}",
                t!(
                    "pkg_registry.cmd.existing_cert_san_not_covering",
                    domains = cert_domains_list.join(",")
                )
            );
        }
    } else {
        let need_generate = match validate_tls_pair(&existing_cert, &existing_key) {
            Ok(()) => match cert_covers_domains(&existing_cert, &cert_domains_list) {
                Ok(true) => false,
                Ok(false) => {
                    warn!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.warn_cert_san_regenerate",
                            domains = cert_domains_list.join(",")
                        )
                    );
                    true
                }
                Err(e) => {
                    warn!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.warn_cert_san_uncheckable",
                            error = format!("{e:#}")
                        )
                    );
                    true
                }
            },
            Err(e) => {
                if existing_cert.exists() || existing_key.exists() {
                    warn!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.warn_existing_cert_unusable",
                            error = format!("{e:#}")
                        )
                    );
                }
                true
            }
        };
        if need_generate {
            if !openssl_available() {
                bail!("{}", t!("pkg_registry.cmd.tls_auto_needs_openssl"));
            }
            auto_generate_tls = true;
        }
    }
    let pingap_tls_mode = if acme_http {
        "acme-http".to_string()
    } else if acme_dns {
        "acme-dns".to_string()
    } else if requested_mode == "manual" || requested_mode == "static" {
        "static".to_string()
    } else {
        "auto".to_string()
    };
    let config_keep = is_acme;
    Ok(IngressPlan {
        mode,
        npm_host: Some(npm_host),
        pypi_host: Some(pypi_host.clone()),
        cert_domains: Some(cert_domains_raw),
        pypi_public_url: Some(pypi_public_url),
        http_port,
        https_port,
        image_tag,
        tls_src,
        auto_generate_tls,
        pingap_tls_mode,
        config_keep,
        acme_dns_provider,
        acme_dns_service_url,
    })
}

/// 向旧 .env.offline 补齐新版本模板新增的配置键（不覆盖已有值；跳过密码占位符）
fn ensure_env_defaults(env_path: &Path, example_path: &Path) -> Result<()> {
    if !env_path.is_file() || !example_path.is_file() {
        return Ok(());
    }
    let existing = read_env_map(env_path);
    let example = fs::read_to_string(example_path)?;
    let mut missing = String::new();
    for line in example.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, _)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key == "DEVPI_ROOT_PASSWORD" || existing.contains_key(key) {
            continue;
        }
        missing.push_str(trimmed);
        missing.push('\n');
    }
    if missing.is_empty() {
        return Ok(());
    }
    let mut out = fs::read_to_string(env_path)?;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&missing);
    fs::write(env_path, out).with_context(|| {
        t!(
            "pkg_registry.cmd.complete_env_failed",
            path = env_path.display()
        )
    })?;
    Ok(())
}

fn read_env_map(env_path: &Path) -> HashMap<String, String> {
    fs::read_to_string(env_path)
        .map(|content| {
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
        })
        .unwrap_or_default()
}

fn set_env_values(env_path: &Path, updates: &[(String, String)]) -> Result<()> {
    let content = fs::read_to_string(env_path).with_context(|| {
        t!(
            "pkg_registry.cmd.read_env_failed",
            path = env_path.display()
        )
    })?;
    let mut handled: HashMap<&str, &str> = updates
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut out = String::new();
    for line in content.lines() {
        let key = line.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
        if let Some((_, value)) = updates.iter().find(|(k, _)| k == key) {
            out.push_str(&format!("{key}={value}\n"));
            handled.remove(key);
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    for (k, v) in updates {
        if handled.remove(k.as_str()).is_some() {
            out.push_str(&format!("{k}={v}\n"));
        }
    }
    fs::write(env_path, out).with_context(|| {
        t!(
            "pkg_registry.cmd.write_env_failed",
            path = env_path.display()
        )
    })?;
    Ok(())
}

#[cfg(unix)]
fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) {}

fn write_verdaccio_htpasswd(path: &Path, user: &str, password: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            t!(
                "pkg_registry.cmd.create_htpasswd_dir_failed",
                path = parent.display()
            )
        })?;
    }
    let hash = bcrypt::hash(password, bcrypt::DEFAULT_COST)
        .context(t!("pkg_registry.cmd.hash_password_failed"))?;
    // 兼容 Apache/Node bcrypt：$2b$ 与 $2y$ 校验等价，沿用常见 $2y$ 前缀
    let hash = hash.replacen("$2b$", "$2y$", 1);
    fs::write(path, format!("{user}:{hash}\n")).with_context(|| {
        t!(
            "pkg_registry.cmd.write_htpasswd_failed",
            path = path.display()
        )
    })?;
    restrict_file_permissions(path);
    Ok(())
}

fn write_credentials_file(path: &Path, lines: &[(String, String)]) -> Result<()> {
    let body: String = lines.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    fs::write(path, body).with_context(|| {
        t!(
            "pkg_registry.cmd.write_credentials_failed",
            path = path.display()
        )
    })?;
    restrict_file_permissions(path);
    Ok(())
}

fn cleanup_stale_staging(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let max_age = Duration::from_secs(24 * 3600);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(consts::STAGING_PREFIX) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && modified.elapsed().unwrap_or_default() > max_age
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn cleanup_old_backups(root: &Path, keep: usize) -> Result<()> {
    if keep == 0 {
        return Ok(());
    }
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    let mut backups: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with(consts::BACKUP_PREFIX) {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    backups.sort_by(|a, b| a.0.cmp(&b.0));
    if backups.len() <= keep {
        return Ok(());
    }
    let remove_count = backups.len() - keep;
    for (name, path) in backups.into_iter().take(remove_count) {
        match fs::remove_dir_all(&path) {
            Ok(()) => println!("{}", t!("pkg_registry.cmd.cleaned_old_backup", name = name)),
            Err(e) => warn!(
                "{}",
                t!(
                    "pkg_registry.cmd.clean_backup_failed",
                    name = name,
                    error = format!("{e:#}")
                )
            ),
        }
    }
    Ok(())
}

/// 在私服根目录下创建暂存目录（与目标 data 同盘 → rename 原子）
fn make_staging(reg: &PkgRegistry) -> Result<PathBuf> {
    let staging = reg
        .root()
        .join(format!("{}{}", consts::STAGING_PREFIX, std::process::id()));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging).with_context(|| {
        t!(
            "pkg_registry.cmd.create_staging_failed",
            path = staging.display()
        )
    })?;
    Ok(staging)
}

/// 首次安装时基于 .env.offline.example 生成 .env.offline：
/// 自动填入随机 DEVPI_ROOT_PASSWORD，并收紧文件权限为 0600。
fn write_env_from_example(example: &Path, env_path: &Path) -> Result<()> {
    let content = fs::read_to_string(example).with_context(|| {
        t!(
            "pkg_registry.cmd.read_env_example_failed",
            path = example.display()
        )
    })?;
    let pw = uuid::Uuid::new_v4().simple().to_string();
    let mut out = String::new();
    let mut saw = false;
    for line in content.lines() {
        if line.starts_with("DEVPI_ROOT_PASSWORD=") {
            out.push_str(&format!("DEVPI_ROOT_PASSWORD={pw}\n"));
            saw = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !saw {
        out.push_str(&format!("DEVPI_ROOT_PASSWORD={pw}\n"));
    }
    fs::write(env_path, out).with_context(|| {
        t!(
            "pkg_registry.cmd.write_env_failed",
            path = env_path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(env_path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 从备份目录恢复数据目录（回滚用）
fn restore_data_backup(data_dir: &Path, backup: &Path) {
    let mut restored = false;
    if let Ok(entries) = fs::read_dir(backup) {
        for entry in entries.flatten() {
            let target = data_dir.join(entry.file_name());
            match bundle::restore_dir_children(&target, &entry.path()) {
                Ok(()) => restored = true,
                Err(e) => warn!(
                    "{}",
                    t!(
                        "pkg_registry.cmd.rollback_data_item_failed",
                        path = target.display(),
                        error = format!("{e:#}")
                    )
                ),
            }
        }
    }
    if restored {
        println!(
            "{}",
            t!("pkg_registry.cmd.data_rolled_back", path = backup.display())
        );
    } else {
        warn!(
            "{}",
            t!(
                "pkg_registry.cmd.data_rollback_empty",
                path = backup.display()
            )
        );
    }
}

fn collect_src_files(src: &Path, rel_prefix: &str, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if name == "data" {
                continue;
            }
            collect_src_files(&entry.path(), &rel, out)?;
        } else if ty.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

/// 备份会被 copy_src_tree 覆盖的现有 src 文件（跳过客户保留文件）
fn snapshot_src_files(src: &Path, root: &Path, backup: &Path) -> Result<Vec<String>> {
    if !src.is_dir() {
        return Ok(Vec::new());
    }
    let mut rels = Vec::new();
    collect_src_files(src, "", &mut rels)?;
    let mut saved = Vec::new();
    for rel in rels {
        if (rel == ".env.offline" || rel == "config/verdaccio/htpasswd") && root.join(&rel).exists()
        {
            continue;
        }
        let target = root.join(&rel);
        if target.is_file() {
            let b = backup.join(&rel);
            if let Some(parent) = b.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&target, &b).with_context(|| {
                format!(
                    "{}",
                    t!(
                        "pkg_registry.cmd.backup_config_failed",
                        from = target.display(),
                        to = b.display()
                    )
                )
            })?;
            saved.push(rel);
        }
    }
    Ok(saved)
}

fn restore_src_snapshot(root: &Path, backup: &Path, saved: &[String]) {
    for rel in saved {
        let from = backup.join(rel);
        let to = root.join(rel);
        if let Some(parent) = to.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(e) = fs::copy(&from, &to) {
            warn!(
                "{}",
                t!(
                    "pkg_registry.cmd.rollback_config_failed",
                    path = to.display(),
                    error = format!("{e:#}")
                )
            );
        }
    }
}

/// 校验 sha256 + manifest + 归档路径安全，返回 manifest
fn verify_bundle_file(bundle_path: &Path) -> Result<bundle::BundleManifest> {
    bundle::verify_sha256(bundle_path)?;
    let manifest = bundle::read_manifest_from_archive(bundle_path)?;
    crate::utils::validate_archive_paths(bundle_path)?;
    println!(
        "{}",
        t!(
            "pkg_registry.cmd.bundle_verified",
            kind = manifest.kind_label(),
            version = manifest.bundle_version,
            arch = manifest.arch,
            schema = manifest.schema_version
        ),
    );
    Ok(manifest)
}

/// 停服务之后替换数据失败时附带的说明：不做自动恢复，告诉用户现状和下一步。
fn replace_failure_context(root: &Path) -> String {
    t!(
        "pkg_registry.cmd.replace_failed_state",
        root = root.display(),
        prefix = consts::BACKUP_PREFIX
    )
    .to_string()
}

/// 停止已在运行的旧服务（仅在 compose 与 .env.offline 都存在时才是完整安装）
async fn stop_if_running(reg: &PkgRegistry) {
    if reg.compose_path().exists()
        && reg.env_path().exists()
        && let Err(e) = reg.down().await
    {
        warn!(
            "{}",
            t!("pkg_registry.cmd.stop_old_failed", error = format!("{e:#}"))
        );
    }
}

/// 首次安装：软件包（images + src）+ 可选数据包（data）
#[allow(clippy::too_many_arguments)]
async fn install(
    package_path: &Path,
    data_path: Option<&Path>,
    mode: Option<&str>,
    verdaccio_port: Option<u16>,
    devpi_port: Option<u16>,
    password: Option<&str>,
    force: bool,
    allow_arch_mismatch: bool,
    ingress_opts: &IngressOptions,
) -> Result<()> {
    if let Some(m) = mode
        && m != "offline"
        && m != "online"
    {
        bail!("{}", t!("pkg_registry.cmd.invalid_mode", mode = m));
    }

    // 0. 零成本的检查放在最前面：已安装且未加 --force 时，不必先花几分钟校验数据包的 sha256
    let reg = PkgRegistry::new()?;
    if !force && reg.compose_path().is_file() && reg.env_path().is_file() {
        bail!(
            "{}",
            t!(
                "pkg_registry.cmd.already_installed",
                dir = reg.root().display()
            ),
        );
    }
    if data_path.is_some() && reg.data_dir().is_dir() {
        // 带数据包重装要替换已有数据；必须在停服务之前发现权限问题
        bundle::ensure_data_replaceable(&reg.data_dir())?;
    }

    // 1. 先校验（不产生任何副作用）
    let manifest = verify_bundle_file(package_path)?;
    if manifest.is_data() {
        bail!("{}", t!("pkg_registry.cmd.package_needs_registry"));
    }
    if manifest.images.is_empty() {
        bail!("{}", t!("pkg_registry.cmd.manifest_no_images"));
    }
    check_bundle_arch(&manifest, allow_arch_mismatch)?;
    if let Some(d) = data_path {
        let dm = verify_bundle_file(d)?;
        if !dm.is_data() {
            bail!("{}", t!("pkg_registry.cmd.data_needs_data"));
        }
        check_bundle_arch(&dm, allow_arch_mismatch)?;
    }

    // 2. 根目录 + 权限预检
    let root = reg.root().to_path_buf();
    fs::create_dir_all(&root).with_context(|| {
        t!(
            "pkg_registry.cmd.create_registry_dir_failed",
            path = root.display()
        )
    })?;
    ensure_writable(&root)?;
    let data_dir = reg.data_dir();
    if data_dir.exists() && data_path.is_none() {
        ensure_writable(&data_dir)?;
    }

    // 入口参数预检（纯读：不产生任何副作用）
    let existing_env = if reg.env_path().is_file() {
        read_env_map(&reg.env_path())
    } else {
        HashMap::new()
    };
    let ingress_plan = resolve_install_ingress(&reg, &manifest, ingress_opts, &existing_env)?;

    cleanup_stale_staging(&root);

    // 3. 暂存 + 执行
    let staging = make_staging(&reg)?;
    let result = install_staged(
        &reg,
        &manifest,
        package_path,
        data_path,
        &staging,
        mode,
        verdaccio_port,
        devpi_port,
        password,
        &ingress_plan,
    )
    .await;
    let _ = fs::remove_dir_all(&staging);
    result
}

#[allow(clippy::too_many_arguments)]
async fn install_staged(
    reg: &PkgRegistry,
    manifest: &bundle::BundleManifest,
    package_path: &Path,
    data_path: Option<&Path>,
    staging: &Path,
    mode: Option<&str>,
    verdaccio_port: Option<u16>,
    devpi_port: Option<u16>,
    password: Option<&str>,
    ingress_plan: &IngressPlan,
) -> Result<()> {
    // 4. 解包软件包（tar 保留 mode）
    bundle::extract_bundle(package_path, staging)?;

    // 5. 加载镜像 + entrypoint 版本自检
    for img in &manifest.images {
        let tar = staging.join(&img.tar);
        if !tar.is_file() {
            bail!(
                "{}",
                t!("pkg_registry.cmd.missing_image_tar", tar = img.tar)
            );
        }
        let loaded = reg.load_image_tar(&tar).await?;
        info!(
            "{}",
            t!(
                "pkg_registry.cmd.image_loaded",
                tar = img.tar,
                name = loaded
            )
        );
    }
    if let Some(devpi_img) = manifest.images.iter().find(|i| i.image.contains("devpi")) {
        verify_devpi_scripts(
            &devpi_img.image,
            &manifest.devpi_entrypoint_sha256,
            &manifest.devpi_root_reset_sha256,
        )?;
    }

    // 6. 若提供数据包：解包到 staging 并做完整性校验（在任何破坏性动作之前）
    let staged_data = if let Some(dp) = data_path {
        let data_staging = staging.join("data-pkg");
        bundle::extract_bundle(dp, &data_staging)?;
        let sd = data_staging.join(consts::DATA_DIR_NAME);
        let counts = bundle::check_data_integrity(&sd)?;
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.data_verified",
                npm = counts.npm_packages,
                devpi = counts.devpi_files,
                wheels = counts.devpi_wheels
            ),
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
        replace_data_with_staging(reg, sd)
            .await
            .with_context(|| replace_failure_context(reg.root()))?
    } else {
        if !data_dir.exists() {
            // 先建好 bind mount 源目录及各自的数据子目录，避免 docker compose 以 root 身份创建；
            // devpi 的 +files 目录是首次缓存下载时才惰性创建的，这里预创建空目录，保证
            // 空缓存安装后 verify/status 即可通过，不会误报“数据不完整”。
            fs::create_dir_all(data_dir.join("verdaccio").join("data")).with_context(|| {
                t!(
                    "pkg_registry.cmd.create_data_dir_failed",
                    path = data_dir.display()
                )
            })?;
            fs::create_dir_all(data_dir.join("devpi").join("+files"))?;
            println!(
                "{}",
                t!(
                    "pkg_registry.cmd.empty_data_initialized",
                    path = data_dir.display()
                ),
            );
        }
        None
    };

    // 9. 写入 compose 源（src/）—— 失败则回滚数据与已覆盖的配置文件
    let src_dir = staging.join("src");
    let src_backup = staging.join("src-backup");
    let env_existed_before = reg.env_path().is_file();
    let htpasswd_path = reg.root().join("config").join("verdaccio").join("htpasswd");
    let htpasswd_existed = htpasswd_path.is_file();
    let saved_src = snapshot_src_files(&src_dir, reg.root(), &src_backup)?;
    let certs_dir = reg.root().join("certs");
    let config_snapshot = snapshot_config_files(
        &[
            reg.env_path(),
            reg.root().join("manifest.json"),
            certs_dir.join("tls.crt"),
            certs_dir.join("tls.key"),
            certs_dir.join("ca.crt"),
            certs_dir.join("ca.key"),
        ],
        &staging.join("config-backup"),
    )?;
    let rollback = |data_dir: &Path, backup: &Option<PathBuf>| {
        if let Some(b) = backup {
            restore_data_backup(data_dir, b);
        }
        restore_src_snapshot(reg.root(), &src_backup, &saved_src);
        restore_config_files(&config_snapshot);
    };
    if let Err(e) = bundle::copy_src_tree(&src_dir, reg.root()) {
        rollback(&data_dir, &backup);
        return Err(e);
    }
    if !reg.env_path().is_file() {
        // 包里只带 .env.offline.example（真实 .env.offline 不入库/随客户改），首次安装时生成
        let example = reg.root().join(".env.offline.example");
        if example.is_file() {
            if let Err(e) = write_env_from_example(&example, &reg.env_path()) {
                rollback(&data_dir, &backup);
                return Err(e);
            }
            println!(
                "{}",
                t!(
                    "pkg_registry.cmd.env_generated",
                    path = reg.env_path().display()
                ),
            );
        } else {
            rollback(&data_dir, &backup);
            bail!("{}", t!("pkg_registry.cmd.src_missing_env_template"));
        }
    }

    // 10. --mode / 端口 / 密码覆盖（仅显式传入时）
    let mut env_updates: Vec<(String, String)> = Vec::new();
    env_updates.push((
        "REGISTRY_SOFTWARE_VERSION".to_string(),
        manifest.bundle_version.clone(),
    ));
    // 统一入口元数据里的绝对 URL 需要对外 base；首次安装自动按本机 IP + 入口端口写入，
    // 之后可用 env --apply --host 或手工修改 .env.offline 覆盖。
    if reg.registry_entry_enabled()
        && reg.registry_public_base_url().is_none()
        && let Some(ip) = detect_host_ip()
    {
        env_updates.push((
            "REGISTRY_PUBLIC_BASE_URL".to_string(),
            format!("http://{ip}:{}", reg.registry_entry_port()),
        ));
    }
    if let Some(p) = verdaccio_port {
        env_updates.push(("VERDACCIO_PORT".to_string(), p.to_string()));
    }
    if let Some(p) = devpi_port {
        env_updates.push(("DEVPI_PORT".to_string(), p.to_string()));
    }
    if let Some(p) = password {
        env_updates.push(("DEVPI_ROOT_PASSWORD".to_string(), p.to_string()));
    }
    if !env_updates.is_empty()
        && let Err(e) = set_env_values(&reg.env_path(), &env_updates)
    {
        rollback(&data_dir, &backup);
        return Err(e);
    }
    if let Some(m) = mode
        && let Err(e) = apply_mode(&reg.env_path(), m)
    {
        rollback(&data_dir, &backup);
        return Err(e);
    }

    // 10.2 补齐新版本 .env 默认键 + 写入 HTTPS 入口配置/证书
    let mut ingress_updates: Vec<(String, String)> = Vec::new();
    if !ingress_plan.mode.is_empty() {
        ingress_updates.push(("REGISTRY_INGRESS".to_string(), ingress_plan.mode.clone()));
    }
    if ingress_plan.mode == "pingap" {
        if let Some(h) = &ingress_plan.npm_host {
            ingress_updates.push(("NPM_PUBLIC_HOST".to_string(), h.clone()));
        }
        if let Some(h) = &ingress_plan.pypi_host {
            ingress_updates.push(("PYPI_PUBLIC_HOST".to_string(), h.clone()));
        }
        if let Some(d) = &ingress_plan.cert_domains {
            ingress_updates.push(("PINGAP_CERT_DOMAINS".to_string(), d.clone()));
        }
        if let Some(u) = &ingress_plan.pypi_public_url {
            ingress_updates.push(("PYPI_PUBLIC_URL".to_string(), u.clone()));
        }
        if let Some(p) = ingress_plan.http_port {
            ingress_updates.push(("PINGAP_HTTP_PORT".to_string(), p.to_string()));
        }
        if let Some(p) = ingress_plan.https_port {
            ingress_updates.push(("PINGAP_HTTPS_PORT".to_string(), p.to_string()));
        }
        ingress_updates.push((
            "PINGAP_TLS_MODE".to_string(),
            ingress_plan.pingap_tls_mode.clone(),
        ));
        ingress_updates.push((
            "PINGAP_CONFIG_KEEP".to_string(),
            if ingress_plan.config_keep { "1" } else { "0" }.to_string(),
        ));
        if ingress_plan.config_keep {
            // ACME 模式使用公共 CA 签发的证书，不注入内部自签 CA；清空旧 DNS 凭据后按需写入
            ingress_updates.push(("PINGAP_CA_CERT".to_string(), String::new()));
            ingress_updates.push((
                "PINGAP_ACME_DNS_PROVIDER".to_string(),
                ingress_plan.acme_dns_provider.clone().unwrap_or_default(),
            ));
            ingress_updates.push((
                "PINGAP_ACME_DNS_SERVICE_URL".to_string(),
                ingress_plan
                    .acme_dns_service_url
                    .clone()
                    .unwrap_or_default(),
            ));
        } else {
            // 非 ACME 模式不使用 DNS API 凭据/内部 CA 环境变量，避免切换模式后残留
            ingress_updates.push(("PINGAP_ACME_DNS_PROVIDER".to_string(), String::new()));
            ingress_updates.push(("PINGAP_ACME_DNS_SERVICE_URL".to_string(), String::new()));
            ingress_updates.push(("PINGAP_CA_CERT".to_string(), String::new()));
        }
    } else if ingress_plan.mode == "none" {
        // 关闭入口时清空 ACME 凭据与自签 CA 信任变量（保留证书文件供后续恢复）
        ingress_updates.push(("PINGAP_ACME_DNS_PROVIDER".to_string(), String::new()));
        ingress_updates.push(("PINGAP_ACME_DNS_SERVICE_URL".to_string(), String::new()));
        ingress_updates.push(("PINGAP_CA_CERT".to_string(), String::new()));
        ingress_updates.push(("PINGAP_CONFIG_KEEP".to_string(), "0".to_string()));
    }
    if let Some(tag) = &ingress_plan.image_tag {
        ingress_updates.push(("PINGAP_IMAGE_TAG".to_string(), tag.clone()));
    }
    if let Err(e) = ensure_env_defaults(&reg.env_path(), &reg.root().join(".env.offline.example")) {
        rollback(&data_dir, &backup);
        return Err(e);
    }
    if !ingress_updates.is_empty()
        && let Err(e) = set_env_values(&reg.env_path(), &ingress_updates)
    {
        rollback(&data_dir, &backup);
        return Err(e);
    }
    if ingress_plan.auto_generate_tls {
        let cert_domains = ingress_plan
            .cert_domains
            .as_deref()
            .context(t!("pkg_registry.cmd.internal_tls_missing_domains"))?;
        let domains = parse_cert_domains(cert_domains)?;
        if let Err(e) = generate_self_signed_tls(reg.root(), &domains) {
            rollback(&data_dir, &backup);
            return Err(e);
        }
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.tls_generated",
                san = domains.join(","),
                path = reg.root().join("certs").join("ca.crt").display()
            ),
        );
    }
    if let Some((cert, key)) = &ingress_plan.tls_src
        && let Err(e) = copy_cert_files(reg.root(), cert, key)
    {
        rollback(&data_dir, &backup);
        return Err(e);
    }
    if ingress_plan.mode == "pingap"
        && let Err(e) = fs::create_dir_all(reg.data_dir().join("pingap"))
    {
        rollback(&data_dir, &backup);
        return Err(e).context(t!("pkg_registry.cmd.create_pingap_dir_failed"));
    }
    if ingress_plan.mode == "pingap"
        && !ingress_plan.config_keep
        && ingress_plan.pingap_tls_mode == "auto"
        && reg.root().join("certs").join("ca.crt").is_file()
        && let Err(e) = set_env_values(
            &reg.env_path(),
            &[("PINGAP_CA_CERT".to_string(), "./certs/ca.crt".to_string())],
        )
    {
        rollback(&data_dir, &backup);
        return Err(e);
    }

    // 10.5 首次安装：自动生成 Verdaccio 发布账号（随机密码，仅存 bcrypt 哈希）与 .credentials（0600）
    let mut credentials_lines: Vec<(String, String)> = Vec::new();
    if !htpasswd_existed {
        let vuser = "nuwax".to_string();
        let vpass = random_password();
        if let Err(e) = write_verdaccio_htpasswd(&htpasswd_path, &vuser, &vpass) {
            rollback(&data_dir, &backup);
            return Err(e);
        }
        credentials_lines.push(("VERDACCIO_USER".to_string(), vuser));
        credentials_lines.push(("VERDACCIO_PASSWORD".to_string(), vpass));
    }
    if let Some(pw) = read_env_map(&reg.env_path()).get("DEVPI_ROOT_PASSWORD")
        && !pw.is_empty()
    {
        credentials_lines.push(("DEVPI_ROOT_PASSWORD".to_string(), pw.clone()));
    }
    let fresh_credentials = !env_existed_before || !htpasswd_existed;

    // 11. 落盘软件包 manifest（供 verify 使用）
    let staged_manifest = staging.join("manifest.json");
    if staged_manifest.is_file()
        && let Err(e) = fs::copy(&staged_manifest, reg.root().join("manifest.json"))
            .with_context(|| t!("pkg_registry.cmd.write_manifest_failed"))
    {
        rollback(&data_dir, &backup);
        return Err(e);
    }

    // 12. 启动并等待 healthy（失败回滚数据与配置；若覆盖旧安装则尝试用旧配置恢复服务）
    let start_result = match reg.up().await {
        Ok(()) => reg.wait_healthy(180).await,
        Err(e) => Err(e),
    };
    if let Err(e) = start_result {
        rollback(&data_dir, &backup);
        if backup.is_some() && reg.compose_path().exists() && reg.env_path().exists() {
            let _ = reg.up().await;
        }
        return Err(e).context(t!("pkg_registry.cmd.start_failed_rolled_back"));
    }
    println!(
        "{}",
        t!(
            "pkg_registry.cmd.started",
            project = consts::PROJECT_NAME,
            dir = reg.root().display()
        ),
    );
    if fresh_credentials
        && !credentials_lines.is_empty()
        && let Err(e) = write_credentials_file(&reg.root().join(".credentials"), &credentials_lines)
    {
        warn!(
            "{}",
            t!(
                "pkg_registry.cmd.write_credentials_warn",
                error = format!("{e:#}")
            )
        );
    } else if fresh_credentials && !credentials_lines.is_empty() {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.credentials_saved",
                path = reg.root().join(".credentials").display()
            ),
        );
    }
    if let Some(b) = &backup {
        println!(
            "{}",
            t!("pkg_registry.cmd.old_data_backed_up", path = b.display())
        );
    }
    Ok(())
}

/// 软件包更新：重载镜像 + 重写 compose 源（数据目录原样保留）
async fn update_package(package_path: &Path, allow_arch_mismatch: bool) -> Result<()> {
    let manifest = verify_bundle_file(package_path)?;
    if manifest.is_data() {
        bail!("{}", t!("pkg_registry.cmd.update_needs_registry"));
    }
    if manifest.images.is_empty() {
        bail!("{}", t!("pkg_registry.cmd.manifest_no_images"));
    }
    check_bundle_arch(&manifest, allow_arch_mismatch)?;

    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    ensure_writable(reg.root())?;
    let existing_env = read_env_map(&reg.env_path());
    if existing_env.get("REGISTRY_INGRESS").map(String::as_str) == Some("pingap") {
        manifest_pingap_image(&manifest)
            .context(t!("pkg_registry.cmd.update_ingress_without_pingap"))?;
        let tls_mode = existing_env
            .get("PINGAP_TLS_MODE")
            .map(String::as_str)
            .unwrap_or("static");
        if !tls_mode.starts_with("acme") {
            let cert = reg.root().join("certs").join("tls.crt");
            let key = reg.root().join("certs").join("tls.key");
            validate_tls_pair(&cert, &key)
                .context(t!("pkg_registry.cmd.update_ingress_cert_missing"))?;
            let domains_raw = existing_env
                .get("PINGAP_CERT_DOMAINS")
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    format!(
                        "{},{}",
                        existing_env
                            .get("NPM_PUBLIC_HOST")
                            .cloned()
                            .unwrap_or_default(),
                        existing_env
                            .get("PYPI_PUBLIC_HOST")
                            .cloned()
                            .unwrap_or_default()
                    )
                });
            let domains = parse_cert_domains(&domains_raw)?;
            if !cert_covers_domains(&cert, &domains)? {
                bail!(
                    "{}",
                    t!(
                        "pkg_registry.cmd.update_ingress_san_not_covering",
                        domains = domains.join(",")
                    )
                );
            }
        }
    }
    cleanup_stale_staging(reg.root());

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
            bail!(
                "{}",
                t!("pkg_registry.cmd.missing_image_tar", tar = img.tar)
            );
        }
        let loaded = reg.load_image_tar(&tar).await?;
        info!(
            "{}",
            t!(
                "pkg_registry.cmd.image_loaded",
                tar = img.tar,
                name = loaded
            )
        );
    }
    if let Some(devpi_img) = manifest.images.iter().find(|i| i.image.contains("devpi")) {
        verify_devpi_scripts(
            &devpi_img.image,
            &manifest.devpi_entrypoint_sha256,
            &manifest.devpi_root_reset_sha256,
        )?;
    }

    // 先备份可能被覆盖的 src 文件（失败回滚）
    let src_dir = staging.join("src");
    let src_backup = staging.join("src-backup");
    let saved_src = snapshot_src_files(&src_dir, reg.root(), &src_backup)?;
    let config_snapshot = snapshot_config_files(
        &[reg.env_path(), reg.root().join("manifest.json")],
        &staging.join("config-backup"),
    )?;
    let restore_all = || {
        restore_src_snapshot(reg.root(), &src_backup, &saved_src);
        restore_config_files(&config_snapshot);
    };

    // 先停服务再重写 compose 源：镜像/配置（mounted 的 verdaccio config 等）要重新加载，
    // 仅靠 compose up -d 在 compose 规格未变时不会重建容器
    stop_if_running(reg).await;

    // 只重写 compose 源（src/），数据目录原样保留；已有 .env.offline/htpasswd 不覆盖
    let write_result: Result<()> = (|| {
        bundle::copy_src_tree(&src_dir, reg.root())?;
        if !reg.env_path().is_file() {
            bail!("{}", t!("pkg_registry.cmd.src_missing_env_template"));
        }
        ensure_env_defaults(&reg.env_path(), &reg.root().join(".env.offline.example"))?;
        let mut updates = vec![(
            "REGISTRY_SOFTWARE_VERSION".to_string(),
            manifest.bundle_version.clone(),
        )];
        if reg.registry_entry_enabled()
            && reg.registry_public_base_url().is_none()
            && let Some(ip) = detect_host_ip()
        {
            updates.push((
                "REGISTRY_PUBLIC_BASE_URL".to_string(),
                format!("http://{ip}:{}", reg.registry_entry_port()),
            ));
        }
        if let Some(img) = manifest_pingap_image(manifest)
            && let Some(tag) = image_tag(&img.image)
        {
            updates.push(("PINGAP_IMAGE_TAG".to_string(), tag));
        }
        set_env_values(&reg.env_path(), &updates)?;
        let staged_manifest = staging.join("manifest.json");
        if staged_manifest.is_file() {
            fs::copy(&staged_manifest, reg.root().join("manifest.json"))
                .context(t!("pkg_registry.cmd.write_manifest_failed"))?;
        }
        Ok(())
    })();
    if let Err(e) = write_result {
        restore_all();
        return Err(e);
    }

    // docker compose up -d 会按配置变化重建容器；数据卷不变
    let start_result = match reg.up().await {
        Ok(()) => reg.wait_healthy(180).await,
        Err(e) => Err(e),
    };
    if let Err(e) = start_result {
        restore_all();
        let _ = reg.up().await;
        return Err(e).context(t!("pkg_registry.cmd.updated_start_failed_rolled_back"));
    }
    println!(
        "{}",
        t!(
            "pkg_registry.cmd.software_updated",
            version = manifest.bundle_version,
            arch = manifest.arch
        ),
    );
    Ok(())
}

/// 数据包更新：只替换 data/（不动镜像、src、.env、已安装 manifest）
async fn update_data(
    bundle_path: &Path,
    keep_backups: usize,
    allow_arch_mismatch: bool,
) -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    let data_dir = reg.data_dir();
    if data_dir.exists() {
        // 权限预检放在最前面（停服务与耗时的 sha256 校验之前）：私服容器以 root 身份写数据目录，
        // 普通用户在 Linux 上移动不了这些内容。在这里失败并提示 sudo，不会影响正在运行的私服；
        // 旧实现只检查 data/ 顶层，等到私服停掉之后才在备份旧数据时失败。
        bundle::ensure_data_replaceable(&data_dir)?;
    }

    let manifest = verify_bundle_file(bundle_path)?;
    if !manifest.is_data() {
        bail!("{}", t!("pkg_registry.cmd.update_data_needs_data"));
    }
    check_bundle_arch(&manifest, allow_arch_mismatch)?;

    cleanup_stale_staging(reg.root());

    let staging = make_staging(&reg)?;
    let result = update_data_staged(&reg, &manifest, bundle_path, &staging).await;
    let _ = fs::remove_dir_all(&staging);
    if result.is_ok() {
        cleanup_old_backups(reg.root(), keep_backups)?;
    }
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
        "{}",
        t!(
            "pkg_registry.cmd.data_verified",
            npm = counts.npm_packages,
            devpi = counts.devpi_files,
            wheels = counts.devpi_wheels
        ),
    );

    stop_if_running(reg).await;
    let data_dir = reg.data_dir();
    // 权限问题已在停服务之前预检过；走到这里再失败属于少见的 I/O 错误。
    // 不做自动恢复：把现状（私服已停、旧数据在哪里）说清楚，重跑同一条命令即可完成替换。
    let backup = replace_data_with_staging(reg, &staged_data)
        .await
        .with_context(|| replace_failure_context(reg.root()))?;

    let start_result = match reg.up().await {
        Ok(()) => reg.wait_healthy(180).await,
        Err(e) => Err(e),
    };
    if let Err(e) = start_result {
        if let Some(b) = &backup {
            restore_data_backup(&data_dir, b);
            let _ = reg.up().await;
        }
        return Err(e).context(t!("pkg_registry.cmd.update_data_start_failed"));
    }
    println!(
        "{}",
        t!("pkg_registry.cmd.data_updated", rev = manifest.data_rev),
    );
    if let Some(b) = &backup {
        println!(
            "{}",
            t!("pkg_registry.cmd.old_data_backed_up", path = b.display())
        );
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
            "{}",
            t!(
                "pkg_registry.cmd.data_dir_not_found",
                path = data_dir.display()
            )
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
    println!(
        "{}",
        t!(
            "pkg_registry.cmd.data_bundle_exported",
            path = pkg.display()
        )
    );
    println!("   sha256: {digest}");
    println!(
        "{}",
        t!("pkg_registry.cmd.export_usage", path = pkg.display())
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
                "{}",
                t!(
                    "pkg_registry.cmd.private_packages_kept",
                    count = restored.len(),
                    names = restored.join(", ")
                ),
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
    fs::create_dir_all(&data_dir).with_context(|| {
        t!(
            "pkg_registry.cmd.create_data_dir_failed",
            path = data_dir.display()
        )
    })?;

    for entry in fs::read_dir(staged_data)? {
        let entry = entry?;
        let name = entry.file_name();
        let target = data_dir.join(&name);
        let backup_sub = backup.join(&name);
        bundle::swap_dir_children(&target, &entry.path(), &backup_sub).with_context(|| {
            t!(
                "pkg_registry.cmd.replace_content_failed",
                path = target.display()
            )
        })?;
    }
    if !had_old {
        // 首次安装没有旧数据可备份，清掉 swap 建出来的空 backup 目录
        let _ = fs::remove_dir_all(&backup);
        return Ok(None);
    }
    Ok(Some(backup))
}

/// 把 `--mode` 写进 `.env.offline`（REGISTRY_MODE 同时驱动 verdaccio 配置与 devpi 模式）。
/// 兼容旧环境：旧版本遗留的 `VERDACCIO_CONFIG=` 行会被移除（新 compose 不再使用该变量）。
fn apply_mode(env_path: &Path, mode: &str) -> Result<()> {
    let content = fs::read_to_string(env_path).with_context(|| {
        t!(
            "pkg_registry.cmd.read_env_failed",
            path = env_path.display()
        )
    })?;
    let mut out = String::new();
    let mut saw_mode = false;
    for line in content.lines() {
        if line.starts_with("REGISTRY_MODE=") {
            out.push_str(&format!("REGISTRY_MODE={mode}\n"));
            saw_mode = true;
        } else if line.starts_with("VERDACCIO_CONFIG=") {
            // 旧版遗留字段：新 compose 改用 config-${REGISTRY_MODE}.yaml 自动选择，移除避免误解
            continue;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !saw_mode {
        out.push_str(&format!("REGISTRY_MODE={mode}\n"));
    }
    fs::write(env_path, out).with_context(|| {
        t!(
            "pkg_registry.cmd.write_env_failed",
            path = env_path.display()
        )
    })?;
    Ok(())
}

/// 校验 devpi 镜像内脚本与 manifest 记录一致（entrypoint.sh + devpi-root-reset.py）
fn verify_devpi_scripts(
    image: &str,
    expected_entrypoint_sha: &str,
    expected_reset_sha: &str,
) -> Result<()> {
    let checks = [
        (
            "entrypoint",
            "/usr/local/bin/entrypoint.sh",
            expected_entrypoint_sha,
        ),
        (
            "devpi-root-reset.py",
            "/usr/local/bin/devpi-root-reset.py",
            expected_reset_sha,
        ),
    ];
    let mut checked_any = false;
    for (label, path, expected) in checks {
        if expected.trim().is_empty() {
            continue;
        }
        checked_any = true;
        let output = Command::new("docker")
            .args(["run", "--rm", "--entrypoint", "sha256sum", image, path])
            .output()
            .with_context(|| t!("pkg_registry.cmd.devpi_check_run_failed", label = label))?;
        if !output.status.success() {
            bail!(
                "{}",
                t!(
                    "pkg_registry.cmd.devpi_check_failed",
                    label = label,
                    code = format!("{:?}", output.status.code()),
                    error = String::from_utf8_lossy(&output.stderr)
                ),
            );
        }
        let actual = String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string();
        if actual != expected {
            bail!(
                "{}",
                t!(
                    "pkg_registry.cmd.devpi_script_mismatch",
                    label = label,
                    expected = expected,
                    actual = actual,
                    image = image,
                    path = path
                ),
            );
        }
    }
    if !checked_any {
        warn!("{}", t!("pkg_registry.cmd.devpi_check_skipped"));
    }
    Ok(())
}

async fn status() -> Result<()> {
    let reg = PkgRegistry::new()?;
    if !reg.compose_path().exists() {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.not_installed_short",
                path = reg.compose_path().display()
            )
        );
        return Ok(());
    }
    reg.ensure_installed()?;
    let env_map = read_env_map(&reg.env_path());
    let mode = env_map
        .get("REGISTRY_MODE")
        .cloned()
        .unwrap_or_else(|| "offline".to_string());
    let verd = env_map
        .get("VERDACCIO_PORT")
        .cloned()
        .unwrap_or_else(|| "4873".to_string());
    let pypi = env_map
        .get("DEVPI_PORT")
        .cloned()
        .unwrap_or_else(|| "3141".to_string());
    let services = reg.status().await?;
    println!(
        "{}",
        t!(
            "pkg_registry.cmd.status_title",
            project = consts::PROJECT_NAME,
            mode = mode
        )
    );
    println!("  npm/pnpm : http://127.0.0.1:{verd}");
    println!("  pip/uv   : http://127.0.0.1:{pypi}/root/pypi/+simple/");
    let python_mirror = reg.python_mirror_enabled();
    if python_mirror {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.python_mirror_status",
                port = reg.python_mirror_port()
            )
        );
    }
    let registry_entry = reg.registry_entry_enabled();
    if registry_entry {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.entry_status",
                port = reg.registry_entry_port()
            )
        );
    }
    let ingress = env_map
        .get("REGISTRY_INGRESS")
        .map(String::as_str)
        .unwrap_or("none");
    if ingress == "pingap" {
        let npm_host = env_map.get("NPM_PUBLIC_HOST").cloned().unwrap_or_default();
        let pypi_host = env_map.get("PYPI_PUBLIC_HOST").cloned().unwrap_or_default();
        let https_port = env_map
            .get("PINGAP_HTTPS_PORT")
            .cloned()
            .unwrap_or_else(|| "443".to_string());
        let suffix = if https_port == "443" {
            String::new()
        } else {
            format!(":{https_port}")
        };
        let tls_mode = env_map
            .get("PINGAP_TLS_MODE")
            .cloned()
            .unwrap_or_else(|| "static".to_string());
        println!("{}", t!("pkg_registry.cmd.https_enabled", mode = tls_mode));
        println!("    npm/pnpm : https://{npm_host}{suffix}");
        println!("    pip/uv   : https://{pypi_host}{suffix}/root/pypi/+simple/");
    } else {
        println!(
            "{}",
            t!("pkg_registry.cmd.https_disabled", ingress = ingress)
        );
    }
    for s in &services {
        if s.name == "pingap" && ingress != "pingap" {
            continue;
        }
        // 关闭了 Python 解释器镜像 / 统一入口（或老软件包没有该服务）时，不列出一个永远停着的容器
        if s.name == "python-mirror" && !python_mirror {
            continue;
        }
        if s.name == "registry-entry" && !registry_entry {
            continue;
        }
        println!("  {:<14} {:?}  {}", s.name, s.status, s.image);
    }
    match bundle::check_data_integrity(&reg.data_dir()) {
        Ok(counts) => println!(
            "{}",
            t!(
                "pkg_registry.cmd.cache_data",
                npm = counts.npm_packages,
                devpi = counts.devpi_files,
                wheels = counts.devpi_wheels
            )
        ),
        Err(_) => println!("{}", t!("pkg_registry.cmd.cache_data_missing")),
    }
    if let Ok(entries) = fs::read_dir(reg.root()) {
        let backups = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(consts::BACKUP_PREFIX)
            })
            .count();
        if backups > 0 {
            println!(
                "{}",
                t!(
                    "pkg_registry.cmd.backups_count",
                    count = backups,
                    path = reg.root().display()
                )
            );
        }
    }
    if let Ok(content) = fs::read_to_string(reg.root().join("manifest.json"))
        && let Ok(m) = serde_json::from_str::<bundle::BundleManifest>(&content)
    {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.installed_version",
                version = m.bundle_version,
                arch = m.arch,
                schema = m.schema_version
            )
        );
    }
    if let Some(pw) = env_map.get("DEVPI_ROOT_PASSWORD")
        && pw.contains("change-me")
    {
        println!("{}", t!("pkg_registry.cmd.password_placeholder_status"));
    }
    Ok(())
}

async fn doctor() -> Result<()> {
    println!("{}", t!("pkg_registry.cmd.doctor_title"));
    let mut critical = 0usize;
    let docker_ok = Command::new("docker")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if docker_ok {
        println!("{}", t!("pkg_registry.cmd.docker_available"));
    } else {
        println!("{}", t!("pkg_registry.cmd.docker_unavailable"));
        critical += 1;
    }
    let compose_ok = Command::new("docker")
        .args(["compose", "version"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if compose_ok {
        println!("{}", t!("pkg_registry.cmd.compose_available"));
    } else {
        println!("{}", t!("pkg_registry.cmd.compose_unavailable"));
        critical += 1;
    }

    let reg = PkgRegistry::new()?;
    if reg.env_path().is_file() {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.config_file",
                path = reg.env_path().display()
            )
        );
        let map = read_env_map(&reg.env_path());
        let mode = map
            .get("REGISTRY_MODE")
            .cloned()
            .unwrap_or_else(|| "offline".to_string());
        let verd: u16 = map
            .get("VERDACCIO_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(4873);
        let pypi: u16 = map
            .get("DEVPI_PORT")
            .and_then(|v| v.parse().ok())
            .unwrap_or(3141);
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.doctor_mode_line",
                mode = mode,
                npm = verd,
                pypi = pypi
            )
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = fs::metadata(reg.env_path()) {
                let perm = meta.permissions().mode() & 0o777;
                if perm & 0o077 != 0 {
                    println!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.env_permissions",
                            path = reg.env_path().display(),
                            perm = format!("{perm:o}")
                        )
                    );
                }
            }
        }
        if map
            .get("DEVPI_ROOT_PASSWORD")
            .map(|p| p.contains("change-me"))
            .unwrap_or(false)
        {
            println!("{}", t!("pkg_registry.cmd.password_placeholder_doctor"));
        }
        for (label, port) in [("npm", verd), ("PyPI", pypi)] {
            match TcpListener::bind(("0.0.0.0", port)) {
                Ok(_) => println!(
                    "{}",
                    t!("pkg_registry.cmd.port_free", label = label, port = port)
                ),
                Err(_) => println!(
                    "{}",
                    t!("pkg_registry.cmd.port_in_use", label = label, port = port)
                ),
            }
        }
        let ingress = map
            .get("REGISTRY_INGRESS")
            .map(String::as_str)
            .unwrap_or("none");
        if ingress == "pingap" {
            let https_port: u16 = map
                .get("PINGAP_HTTPS_PORT")
                .and_then(|v| v.parse().ok())
                .unwrap_or(443);
            let http_port: u16 = map
                .get("PINGAP_HTTP_PORT")
                .and_then(|v| v.parse().ok())
                .unwrap_or(80);
            let npm_host = map.get("NPM_PUBLIC_HOST").cloned().unwrap_or_default();
            let pypi_host = map.get("PYPI_PUBLIC_HOST").cloned().unwrap_or_default();
            if valid_public_host(&npm_host)
                && valid_public_host(&pypi_host)
                && npm_host != pypi_host
            {
                println!(
                    "{}",
                    t!(
                        "pkg_registry.cmd.ingress_domains",
                        npm = npm_host,
                        pypi = pypi_host
                    )
                );
            } else {
                println!(
                    "{}",
                    t!(
                        "pkg_registry.cmd.ingress_domains_invalid",
                        npm = format!("{npm_host:?}"),
                        pypi = format!("{pypi_host:?}")
                    )
                );
                critical += 1;
            }
            let tls_mode = map
                .get("PINGAP_TLS_MODE")
                .cloned()
                .unwrap_or_else(|| "static".to_string());
            if tls_mode == "acme-dns" {
                let provider = map
                    .get("PINGAP_ACME_DNS_PROVIDER")
                    .cloned()
                    .unwrap_or_default();
                let service_url = map
                    .get("PINGAP_ACME_DNS_SERVICE_URL")
                    .cloned()
                    .unwrap_or_default();
                if matches!(
                    provider.as_str(),
                    "ali" | "cf" | "huawei" | "tencent" | "webhook"
                ) && !service_url.trim().is_empty()
                {
                    println!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.ingress_cert_acme_dns",
                            provider = provider
                        )
                    );
                } else {
                    println!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.ingress_acme_dns_incomplete",
                            provider = format!("{provider:?}")
                        )
                    );
                    critical += 1;
                }
            } else if tls_mode.starts_with("acme") {
                println!(
                    "{}",
                    t!("pkg_registry.cmd.ingress_cert_acme", mode = tls_mode)
                );
            } else {
                let cert = reg.root().join("certs").join("tls.crt");
                let key = reg.root().join("certs").join("tls.key");
                let mut cert_ok = true;
                match validate_tls_pair(&cert, &key) {
                    Ok(()) => println!("{}", t!("pkg_registry.cmd.ingress_cert_ok")),
                    Err(e) => {
                        println!(
                            "{}",
                            t!(
                                "pkg_registry.cmd.ingress_cert_invalid",
                                error = format!("{e:#}")
                            )
                        );
                        critical += 1;
                        cert_ok = false;
                    }
                }
                if cert_ok {
                    let domains_raw = map
                        .get("PINGAP_CERT_DOMAINS")
                        .filter(|s| !s.trim().is_empty())
                        .cloned()
                        .unwrap_or_else(|| format!("{npm_host},{pypi_host}"));
                    match parse_cert_domains(&domains_raw).and_then(|domains| {
                        cert_covers_domains(&cert, &domains).map(|ok| (domains, ok))
                    }) {
                        Ok((_, true)) => println!("{}", t!("pkg_registry.cmd.ingress_san_ok")),
                        Ok((domains, false)) => {
                            println!(
                                "{}",
                                t!(
                                    "pkg_registry.cmd.ingress_san_missing",
                                    domains = domains.join(",")
                                )
                            );
                            critical += 1;
                        }
                        Err(e) => {
                            println!(
                                "{}",
                                t!(
                                    "pkg_registry.cmd.ingress_san_error",
                                    error = format!("{e:#}")
                                )
                            );
                            critical += 1;
                        }
                    }
                }
            }
            for (label, port) in [("HTTP", http_port), ("HTTPS", https_port)] {
                if port == 0 {
                    continue;
                }
                match TcpListener::bind(("0.0.0.0", port)) {
                    Ok(_) => println!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.ingress_port_free",
                            label = label,
                            port = port
                        )
                    ),
                    Err(_) => {
                        println!(
                            "{}",
                            t!(
                                "pkg_registry.cmd.ingress_port_in_use",
                                label = label,
                                port = port
                            )
                        )
                    }
                }
            }
            if docker_ok
                && Command::new("docker")
                    .args([
                        "inspect",
                        "-f",
                        "{{.State.Running}}",
                        "packages-registry-pingap",
                    ])
                    .output()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
                    .unwrap_or(false)
            {
                match Command::new("docker")
                    .args([
                        "exec",
                        "packages-registry-pingap",
                        "pingap",
                        "-c",
                        "/opt/pingap/conf/pingap.toml",
                        "-t",
                        "--strict",
                    ])
                    .output()
                {
                    Ok(o) if o.status.success() => {
                        println!("{}", t!("pkg_registry.cmd.pingap_config_ok"))
                    }
                    Ok(o) => {
                        println!(
                            "{}",
                            t!(
                                "pkg_registry.cmd.pingap_config_invalid",
                                error = String::from_utf8_lossy(&o.stderr).trim()
                            )
                        );
                        critical += 1;
                    }
                    Err(e) => println!("{}", t!("pkg_registry.cmd.pingap_config_error", error = e)),
                }
            }
        }
    } else {
        println!(
            "{}",
            t!(
                "pkg_registry.cmd.doctor_not_installed",
                path = reg.env_path().display()
            )
        );
    }

    if reg.data_dir().exists() {
        match bundle::check_data_integrity(&reg.data_dir()) {
            Ok(c) => println!(
                "{}",
                t!(
                    "pkg_registry.cmd.integrity_ok",
                    npm = c.npm_packages,
                    devpi = c.devpi_files,
                    wheels = c.devpi_wheels
                )
            ),
            Err(e) => println!(
                "{}",
                t!(
                    "pkg_registry.cmd.integrity_missing",
                    error = format!("{e:#}")
                )
            ),
        }
    }
    if reg.compose_path().is_file() && reg.env_path().is_file() && docker_ok {
        match reg.status().await {
            Ok(services) => {
                let python_mirror = reg.python_mirror_enabled();
                let registry_entry = reg.registry_entry_enabled();
                for s in &services {
                    // 关闭的 Python 解释器镜像 / 统一入口（或老软件包没有该服务）不列出，避免把本就不该有的容器报成异常
                    if s.name == "python-mirror" && !python_mirror {
                        continue;
                    }
                    if s.name == "registry-entry" && !registry_entry {
                        continue;
                    }
                    println!(
                        "{}",
                        t!(
                            "pkg_registry.cmd.container_line",
                            name = format!("{:<14}", s.name),
                            status = format!("{:?}", s.status),
                            image = s.image
                        )
                    );
                }
            }
            Err(e) => println!(
                "{}",
                t!(
                    "pkg_registry.cmd.container_status_failed",
                    error = format!("{e:#}")
                )
            ),
        }
    }
    if critical > 0 {
        bail!(
            "{}",
            t!("pkg_registry.cmd.doctor_critical", count = critical)
        );
    }
    println!("{}", t!("pkg_registry.cmd.doctor_done"));
    Ok(())
}

async fn start() -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    reg.up().await?;
    reg.wait_healthy(180).await?;
    println!("{}", t!("pkg_registry.cmd.started_healthy"));
    Ok(())
}

async fn stop() -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    reg.down().await?;
    println!("{}", t!("pkg_registry.cmd.stopped"));
    Ok(())
}

async fn restart() -> Result<()> {
    let reg = PkgRegistry::new()?;
    reg.ensure_installed()?;
    reg.restart().await?;
    println!("{}", t!("pkg_registry.cmd.restarted"));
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
        "{}",
        t!(
            "pkg_registry.cmd.integrity_line",
            npm = counts.npm_packages,
            devpi = counts.devpi_files,
            wheels = counts.devpi_wheels
        )
    );
    let mf = reg.root().join("manifest.json");
    if mf.is_file() {
        println!(
            "{}",
            t!("pkg_registry.cmd.installed_manifest", path = mf.display())
        );
    } else {
        warn!(
            "{}",
            t!(
                "pkg_registry.cmd.manifest_missing_warn",
                path = mf.display()
            )
        );
    }
    Ok(())
}

async fn uninstall(purge_data: bool) -> Result<()> {
    let reg = PkgRegistry::new()?;
    if purge_data {
        let data = reg.data_dir();
        // 先确认数据删得掉，再动容器。否则普通用户会得到「容器已删、数据还在」的半成品状态：
        // 私服运行后数据目录里有容器以 root 写出的内容，删除它们需要 sudo。
        if data.exists() {
            bundle::ensure_tree_removable(&data)?;
        }
    }
    if reg.compose_path().is_file()
        && reg.env_path().is_file()
        && let Err(e) = reg.down().await
    {
        warn!(
            "{}",
            t!(
                "pkg_registry.cmd.uninstall_stop_failed",
                error = format!("{e:#}")
            )
        );
    }
    if purge_data {
        let data = reg.data_dir();
        if data.exists() {
            fs::remove_dir_all(&data)
                .with_context(|| t!("pkg_registry.cmd.purge_failed", path = data.display()))?;
            println!(
                "{}",
                t!("pkg_registry.cmd.data_deleted", path = data.display())
            );
        }
    }
    if purge_data {
        println!("{}", t!("pkg_registry.cmd.uninstalled_purged"));
    } else {
        println!("{}", t!("pkg_registry.cmd.uninstalled_kept"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_mode_sets_single_var_and_drops_legacy_config() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-mode-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let env_path = tmp.join(".env.offline");
        fs::write(
            &env_path,
            "VERDACCIO_PORT=4873\nREGISTRY_MODE=offline\nVERDACCIO_CONFIG=config-offline.yaml\nDEVPI_PORT=3141\n",
        )
        .unwrap();
        apply_mode(&env_path, "online").unwrap();
        let out = fs::read_to_string(&env_path).unwrap();
        assert!(out.contains("REGISTRY_MODE=online\n"));
        assert!(!out.contains("VERDACCIO_CONFIG"));
        assert!(out.contains("DEVPI_PORT=3141"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn env_from_example_randomizes_password_and_restricts_mode() {
        let tmp = std::env::temp_dir().join(format!("pkgreg-env-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let example = tmp.join(".env.offline.example");
        fs::write(
            &example,
            "REGISTRY_MODE=offline\nDEVPI_ROOT_PASSWORD=change-me-before-delivery\n",
        )
        .unwrap();
        let env_path = tmp.join(".env.offline");
        write_env_from_example(&example, &env_path).unwrap();
        let out = fs::read_to_string(&env_path).unwrap();
        assert!(!out.contains("change-me-before-delivery"));
        let line = out
            .lines()
            .find(|l| l.starts_with("DEVPI_ROOT_PASSWORD="))
            .unwrap();
        let pw = &line["DEVPI_ROOT_PASSWORD=".len()..];
        assert_eq!(pw.len(), 32);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&env_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn auto_tls_generation_creates_ca_and_server_cert() {
        if !openssl_available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("pkgreg-autotls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        generate_self_signed_tls(
            &root,
            &["npm.pkg.test".to_string(), "pypi.pkg.test".to_string()],
        )
        .unwrap();
        let certs = root.join("certs");
        for name in ["ca.crt", "ca.key", "tls.crt", "tls.key"] {
            assert!(certs.join(name).is_file(), "missing {name}");
        }
        validate_tls_pair(&certs.join("tls.crt"), &certs.join("tls.key")).unwrap();
        let verify = Command::new("openssl")
            .args(["verify", "-CAfile"])
            .arg(certs.join("ca.crt"))
            .arg(certs.join("tls.crt"))
            .output()
            .unwrap();
        assert!(
            verify.status.success(),
            "{}",
            String::from_utf8_lossy(&verify.stderr)
        );
        let san = Command::new("openssl")
            .args(["x509", "-in"])
            .arg(certs.join("tls.crt"))
            .args(["-noout", "-ext", "subjectAltName"])
            .output()
            .unwrap();
        let san = String::from_utf8_lossy(&san.stdout);
        assert!(
            san.contains("npm.pkg.test") && san.contains("pypi.pkg.test"),
            "{san}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let key_mode = fs::metadata(certs.join("tls.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let ca_key_mode = fs::metadata(certs.join("ca.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(key_mode, 0o600);
            assert_eq!(ca_key_mode, 0o600);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_ingress_host_change_checks_cert_san() {
        if !openssl_available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("pkgreg-san-plan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let reg = PkgRegistry::at(root.clone()).unwrap();
        let manifest = bundle::BundleManifest {
            schema_version: 1,
            kind: "registry".to_string(),
            bundle_version: "0.1.0".to_string(),
            arch: "amd64".to_string(),
            created_at: String::new(),
            data_rev: String::new(),
            images: vec![bundle::BundleImage {
                image: "packages-registry/pingap:0.17.0-registry-r4".to_string(),
                tar: "images/pingap.tar".to_string(),
                sha256: String::new(),
            }],
            devpi_entrypoint_sha256: String::new(),
            devpi_root_reset_sha256: String::new(),
            packages: Default::default(),
        };
        generate_self_signed_tls(
            &root,
            &[
                "npm.old.test".to_string(),
                "pypi.old.test".to_string(),
                "*.wild.test".to_string(),
            ],
        )
        .unwrap();
        let certs = root.join("certs");
        assert!(
            cert_covers_domains(
                &certs.join("tls.crt"),
                &["npm.old.test".to_string(), "pypi.old.test".to_string()]
            )
            .unwrap()
        );
        assert!(cert_covers_domains(&certs.join("tls.crt"), &["a.wild.test".to_string()]).unwrap());
        assert!(
            !cert_covers_domains(&certs.join("tls.crt"), &["a.b.wild.test".to_string()]).unwrap()
        );

        let auto_old = IngressOptions {
            mode: Some("pingap".to_string()),
            npm_host: Some("npm.old.test".to_string()),
            pypi_host: Some("pypi.old.test".to_string()),
            ..Default::default()
        };
        let plan = resolve_install_ingress(&reg, &manifest, &auto_old, &HashMap::new()).unwrap();
        assert!(!plan.auto_generate_tls);

        let auto_new = IngressOptions {
            npm_host: Some("npm.new.test".to_string()),
            pypi_host: Some("pypi.new.test".to_string()),
            ..auto_old.clone()
        };
        let plan = resolve_install_ingress(&reg, &manifest, &auto_new, &HashMap::new()).unwrap();
        assert!(plan.auto_generate_tls);

        let manual_new = IngressOptions {
            tls_mode: Some("manual".to_string()),
            ..auto_new
        };
        assert!(resolve_install_ingress(&reg, &manifest, &manual_new, &HashMap::new()).is_err());

        let static_missing = {
            let _ = fs::remove_file(certs.join("tls.crt"));
            IngressOptions {
                mode: Some("pingap".to_string()),
                npm_host: Some("npm.old.test".to_string()),
                pypi_host: Some("pypi.old.test".to_string()),
                ..Default::default()
            }
        };
        let _ = fs::remove_file(certs.join("tls.key"));
        let mut static_env = HashMap::new();
        static_env.insert("PINGAP_TLS_MODE".to_string(), "static".to_string());
        assert!(resolve_install_ingress(&reg, &manifest, &static_missing, &static_env).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_ingress_auto_mode_marks_generation_when_no_cert() {
        if !openssl_available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("pkgreg-auto-plan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let reg = PkgRegistry::at(root.clone()).unwrap();
        let manifest = bundle::BundleManifest {
            schema_version: 1,
            kind: "registry".to_string(),
            bundle_version: "0.1.0".to_string(),
            arch: "amd64".to_string(),
            created_at: String::new(),
            data_rev: String::new(),
            images: vec![bundle::BundleImage {
                image: "packages-registry/pingap:0.17.0-registry-r1".to_string(),
                tar: "images/pingap.tar".to_string(),
                sha256: String::new(),
            }],
            devpi_entrypoint_sha256: String::new(),
            devpi_root_reset_sha256: String::new(),
            packages: Default::default(),
        };
        let opts = IngressOptions {
            mode: Some("pingap".to_string()),
            npm_host: Some("npm.pkg.test".to_string()),
            pypi_host: Some("pypi.pkg.test".to_string()),
            ..Default::default()
        };
        let plan = resolve_install_ingress(&reg, &manifest, &opts, &HashMap::new()).unwrap();
        assert!(plan.auto_generate_tls);
        assert_eq!(plan.image_tag.as_deref(), Some("0.17.0-registry-r1"));
        let manual = IngressOptions {
            tls_mode: Some("manual".to_string()),
            ..opts
        };
        let err = resolve_install_ingress(&reg, &manifest, &manual, &HashMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("--tls-mode manual"), "unexpected: {err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn generate_auto_tls_ip_san() {
        if !openssl_available() {
            return;
        }
        let root = std::env::temp_dir().join(format!("pkgreg-iptls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        generate_self_signed_tls(&root, &["10.0.0.5".to_string(), "npm.pkg.test".to_string()])
            .unwrap();
        let cert = root.join("certs").join("tls.crt");
        assert!(cert_covers_domains(&cert, &["10.0.0.5".to_string()]).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_ingress_acme_modes() {
        let root = std::env::temp_dir().join(format!("pkgreg-acme-plan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let reg = PkgRegistry::at(root.clone()).unwrap();
        let manifest = bundle::BundleManifest {
            schema_version: 1,
            kind: "registry".to_string(),
            bundle_version: "0.1.0".to_string(),
            arch: "amd64".to_string(),
            created_at: String::new(),
            data_rev: String::new(),
            images: vec![bundle::BundleImage {
                image: "packages-registry/pingap:0.17.0-registry-r4".to_string(),
                tar: "images/pingap.tar".to_string(),
                sha256: String::new(),
            }],
            devpi_entrypoint_sha256: String::new(),
            devpi_root_reset_sha256: String::new(),
            packages: Default::default(),
        };
        let base = IngressOptions {
            mode: Some("pingap".to_string()),
            npm_host: Some("npm.example.com".to_string()),
            pypi_host: Some("pypi.example.com".to_string()),
            ..Default::default()
        };
        let http = IngressOptions {
            tls_mode: Some("acme-http".to_string()),
            ..base.clone()
        };
        let plan = resolve_install_ingress(&reg, &manifest, &http, &HashMap::new()).unwrap();
        assert_eq!(plan.pingap_tls_mode, "acme-http");
        assert!(plan.config_keep);
        assert!(!plan.auto_generate_tls);
        assert!(plan.tls_src.is_none());

        let dns_missing = IngressOptions {
            tls_mode: Some("acme-dns".to_string()),
            ..base.clone()
        };
        let err = resolve_install_ingress(&reg, &manifest, &dns_missing, &HashMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("acme-dns-provider"), "unexpected: {err}");

        let dns = IngressOptions {
            tls_mode: Some("acme-dns".to_string()),
            acme_dns_provider: Some("cf".to_string()),
            acme_dns_service_url: Some("https://api.cloudflare.com?token=TEST".to_string()),
            ..base.clone()
        };
        let plan = resolve_install_ingress(&reg, &manifest, &dns, &HashMap::new()).unwrap();
        assert_eq!(plan.pingap_tls_mode, "acme-dns");
        assert!(plan.config_keep);
        assert_eq!(plan.acme_dns_provider.as_deref(), Some("cf"));
        assert!(plan.acme_dns_service_url.is_some());

        let with_port = IngressOptions {
            https_port: Some(8443),
            ..dns.clone()
        };
        let plan = resolve_install_ingress(&reg, &manifest, &with_port, &HashMap::new()).unwrap();
        assert_eq!(
            plan.pypi_public_url.as_deref(),
            Some("https://pypi.example.com:8443")
        );

        let bad_provider = IngressOptions {
            acme_dns_provider: Some("unknown".to_string()),
            ..dns.clone()
        };
        assert!(resolve_install_ingress(&reg, &manifest, &bad_provider, &HashMap::new()).is_err());

        let wildcard_dns = IngressOptions {
            cert_domains: Some("*.example.com, example.com".to_string()),
            ..dns.clone()
        };
        let plan =
            resolve_install_ingress(&reg, &manifest, &wildcard_dns, &HashMap::new()).unwrap();
        assert_eq!(
            plan.cert_domains.as_deref(),
            Some("*.example.com,example.com")
        );

        let wildcard_http = IngressOptions {
            cert_domains: Some("*.example.com,example.com".to_string()),
            ..http.clone()
        };
        let err = resolve_install_ingress(&reg, &manifest, &wildcard_http, &HashMap::new())
            .unwrap_err()
            .to_string();
        // 默认语言是英文；报错文案走 t!，这里断言英文原文
        assert!(
            err.contains("does not support wildcard"),
            "unexpected: {err}"
        );

        let bad_domains = IngressOptions {
            cert_domains: Some("bad host".to_string()),
            ..http.clone()
        };
        assert!(resolve_install_ingress(&reg, &manifest, &bad_domains, &HashMap::new()).is_err());

        let conflict = IngressOptions {
            tls_cert: Some(PathBuf::from("/tmp/x.crt")),
            tls_key: Some(PathBuf::from("/tmp/x.key")),
            ..http
        };
        assert!(resolve_install_ingress(&reg, &manifest, &conflict, &HashMap::new()).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn public_host_validation_rejects_bad_names() {
        assert!(valid_public_host("npm.pkg.example.internal"));
        assert!(valid_public_host("pkg.example"));
        assert!(!valid_public_host(""));
        assert!(!valid_public_host("bad host"));
        assert!(!valid_public_host("https://npm.pkg.example"));
        assert!(!valid_public_host("-bad.example"));
    }

    #[test]
    fn manifest_pingap_image_and_tag_extraction() {
        let manifest = bundle::BundleManifest {
            schema_version: 1,
            kind: "registry".to_string(),
            bundle_version: "0.1.0".to_string(),
            arch: "amd64".to_string(),
            created_at: String::new(),
            data_rev: String::new(),
            images: vec![
                bundle::BundleImage {
                    image: "packages-registry/devpi:6.20.3-r2".to_string(),
                    tar: "images/devpi.tar".to_string(),
                    sha256: String::new(),
                },
                bundle::BundleImage {
                    image: "packages-registry/pingap:0.17.0-registry-r1".to_string(),
                    tar: "images/pingap.tar".to_string(),
                    sha256: String::new(),
                },
            ],
            devpi_entrypoint_sha256: String::new(),
            devpi_root_reset_sha256: String::new(),
            packages: Default::default(),
        };
        let img = manifest_pingap_image(&manifest).expect("pingap image");
        assert_eq!(image_tag(&img.image).as_deref(), Some("0.17.0-registry-r1"));
        assert_eq!(
            image_tag("registry.example:5000/ns/pingap:1.2.3").as_deref(),
            Some("1.2.3")
        );
    }

    #[test]
    fn resolve_ingress_requires_bundle_image_and_hosts() {
        let root = std::env::temp_dir().join(format!("pkgreg-ingress-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let reg = PkgRegistry::at(root.clone()).unwrap();
        let manifest = bundle::BundleManifest {
            schema_version: 1,
            kind: "registry".to_string(),
            bundle_version: "0.1.0".to_string(),
            arch: "amd64".to_string(),
            created_at: String::new(),
            data_rev: String::new(),
            images: vec![bundle::BundleImage {
                image: "packages-registry/devpi:6.20.3-r2".to_string(),
                tar: "images/devpi.tar".to_string(),
                sha256: String::new(),
            }],
            devpi_entrypoint_sha256: String::new(),
            devpi_root_reset_sha256: String::new(),
            packages: Default::default(),
        };
        let opts = IngressOptions {
            mode: Some("pingap".to_string()),
            npm_host: Some("npm.pkg.test".to_string()),
            pypi_host: Some("pypi.pkg.test".to_string()),
            ..Default::default()
        };
        let err = resolve_install_ingress(&reg, &manifest, &opts, &HashMap::new())
            .unwrap_err()
            .to_string();
        assert!(err.contains("Pingap"), "unexpected: {err}");
        let _ = fs::remove_dir_all(&root);
    }
}
