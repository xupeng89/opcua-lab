//! MQTT over TLS：把配置里的证书路径翻译成 rumqttc 的 transport。
//!
//! 三种组合：
//! - 不配 `tls`：明文 TCP，走 rumqttc 默认；
//! - 配 `ca_file`：单向认证，用指定 CA 校验 broker；
//! - 再加 `client_cert_file` / `client_key_file`：双向认证。
//!
//! `insecure_skip_verify` 是调试开关：自签 broker 没有可信 CA 时跳过证书与
//! 握手签名校验。它不加密以外的东西，生产环境不要开。

use anyhow::{Context, Result, bail};
use rumqttc::{
    TlsConfiguration, Transport,
    tokio_rustls::rustls::{
        self, ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    },
};
use std::{fs, path::Path, sync::Arc};

use comm_config::MqttTlsConfig;

/// 配置 → rumqttc transport；调用方只在配了 `tls` 段时调用它。
pub(crate) fn transport(config: &MqttTlsConfig) -> Result<Transport> {
    // 先把纯配置错误拦在最前面：不匹配的 cert/key 组合不该受系统根证书库加载结果影响。
    if config.client_cert_file.is_some() != config.client_key_file.is_some() {
        bail!("client_cert_file 与 client_key_file 必须同时配置");
    }

    let roots = root_store(config)?;

    let builder = ClientConfig::builder().with_root_certificates(roots);
    let mut client = match (&config.client_cert_file, &config.client_key_file) {
        (Some(cert), Some(key)) => builder
            .with_client_auth_cert(load_certs(Path::new(cert))?, load_key(Path::new(key))?)
            .with_context(|| format!("MQTT TLS 客户端证书与私钥不匹配: {cert}"))?,
        _ => builder.with_no_client_auth(),
    };

    if config.insecure_skip_verify {
        client
            .dangerous()
            .set_certificate_verifier(Arc::new(SkipServerVerification::new()));
    }

    Ok(Transport::Tls(TlsConfiguration::Rustls(Arc::new(client))))
}

fn root_store(config: &MqttTlsConfig) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();

    match &config.ca_file {
        Some(raw) => {
            let certs = load_certs(Path::new(raw))?;
            let (added, ignored) = roots.add_parsable_certificates(certs);
            if added == 0 {
                bail!("MQTT TLS CA 证书 {raw} 中没有可用证书");
            }
            if ignored > 0 {
                comm_core::log_err!("[mqtt] CA 证书 {raw} 有 {ignored} 张无法解析，已跳过");
            }
        }
        None => {
            for cert in rustls_native_certs::load_native_certs().context("加载系统根证书失败")?
            {
                // 系统证书库偶有坏证书：跳过而不是整体失败。
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                bail!("系统根证书为空；请显式配置 TLS ca_file");
            }
        }
    }

    Ok(roots)
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bytes = fs::read(path).with_context(|| format!("读取证书失败: {}", path.display()))?;
    let certs = rustls_pemfile::certs(&mut bytes.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("解析证书 PEM 失败: {}", path.display()))?;
    if certs.is_empty() {
        bail!("证书文件里没有 CERTIFICATE: {}", path.display());
    }
    Ok(certs)
}

fn load_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let bytes = fs::read(path).with_context(|| format!("读取私钥失败: {}", path.display()))?;
    rustls_pemfile::private_key(&mut bytes.as_slice())
        .with_context(|| format!("解析私钥 PEM 失败: {}", path.display()))?
        .with_context(|| format!("私钥文件里没有可用私钥: {}", path.display()))
}

/// 跳过服务端证书与签名校验；只用于自签调试。
#[derive(Debug)]
struct SkipServerVerification(Arc<rustls::crypto::CryptoProvider>);

impl SkipServerVerification {
    fn new() -> Self {
        Self(Arc::new(rustls::crypto::ring::default_provider()))
    }
}

impl ServerCertVerifier for SkipServerVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::transport;
    use comm_config::MqttTlsConfig;

    fn config(ca: Option<&str>) -> MqttTlsConfig {
        MqttTlsConfig {
            ca_file: ca.map(str::to_owned),
            client_cert_file: None,
            client_key_file: None,
            insecure_skip_verify: false,
        }
    }

    fn error_of(result: anyhow::Result<rumqttc::Transport>) -> String {
        match result {
            Ok(_) => panic!("应当返回错误"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn missing_ca_file_is_reported() {
        let error = error_of(transport(&config(Some("/nonexistent/ca.pem"))));
        assert!(error.contains("读取证书失败"), "{error}");
    }

    #[test]
    fn client_cert_without_key_is_rejected() {
        let mut tls = config(None);
        tls.client_cert_file = Some("/tmp/cert.pem".into());
        let error = error_of(transport(&tls));
        assert!(error.contains("必须同时配置"), "{error}");
    }
}
