//! 基准测试本地自签名 PKI（ECDSA P-256 根 CA + localhost / 127.0.0.1 叶证书）。
//!
//! 同时为服务端 BoringSSL `SslAcceptor`（H1.1 / H2 ALPN）与 `quiche`（H3 PEM 文件）提供证书材料，
//! 并为客户端构造匹配的 `dtool::TlsConfig`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use boring::asn1::Asn1Time;
use boring::bn::{BigNum, MsbOption};
use boring::ec::{EcGroup, EcKey};
use boring::hash::MessageDigest;
use boring::nid::Nid;
use boring::pkey::{PKey, Private};
use boring::ssl::{AlpnError, SslAcceptor, SslMethod, SslMode};
use boring::x509::extension::{
    BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName,
};
use boring::x509::{X509, X509Builder, X509Name};
use dtool::TlsConfig;

/// 自动清理的临时文件路径守卫。
pub struct TempFileGuard(PathBuf);

impl TempFileGuard {
    pub fn in_dir(dir: &Path, name: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "dtool_bench_{}_{}_{}",
            std::process::id(),
            id,
            name
        ));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }

    pub fn in_temp(name: &str) -> Self {
        Self::in_dir(&std::env::temp_dir(), name)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 进程内动态签发的基准测试证书体系。
pub struct BenchPki {
    ca_pem: Vec<u8>,
    leaf_cert: X509,
    leaf_key: PKey<Private>,
    cert_file: TempFileGuard,
    key_file: TempFileGuard,
}

impl BenchPki {
    pub fn generate() -> Self {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).expect("P-256 椭圆曲线可用");
        let ca_key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();

        let mut ca_name = X509Name::builder().unwrap();
        ca_name
            .append_entry_by_text("CN", "dtool-bench-root-ca")
            .unwrap();
        let ca_name = ca_name.build();

        let mut ca_builder = X509Builder::new().unwrap();
        ca_builder.set_version(2).unwrap();
        let mut serial = BigNum::new().unwrap();
        serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        ca_builder
            .set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();
        ca_builder.set_subject_name(&ca_name).unwrap();
        ca_builder.set_issuer_name(&ca_name).unwrap();
        ca_builder.set_pubkey(&ca_key).unwrap();
        ca_builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        ca_builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        ca_builder
            .append_extension(&BasicConstraints::new().critical().ca().build().unwrap())
            .unwrap();
        ca_builder
            .append_extension(
                &KeyUsage::new()
                    .critical()
                    .key_cert_sign()
                    .crl_sign()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        ca_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let ca_cert = ca_builder.build();
        let ca_pem = ca_cert.to_pem().unwrap();

        let leaf_key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut leaf_name = X509Name::builder().unwrap();
        leaf_name.append_entry_by_text("CN", "localhost").unwrap();
        let leaf_name = leaf_name.build();

        let mut leaf_builder = X509Builder::new().unwrap();
        leaf_builder.set_version(2).unwrap();
        let mut leaf_serial = BigNum::new().unwrap();
        leaf_serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        leaf_builder
            .set_serial_number(&leaf_serial.to_asn1_integer().unwrap())
            .unwrap();
        leaf_builder.set_subject_name(&leaf_name).unwrap();
        leaf_builder.set_issuer_name(&ca_name).unwrap();
        leaf_builder.set_pubkey(&leaf_key).unwrap();
        leaf_builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        leaf_builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        leaf_builder
            .append_extension(&BasicConstraints::new().build().unwrap())
            .unwrap();
        leaf_builder
            .append_extension(
                &KeyUsage::new()
                    .critical()
                    .digital_signature()
                    .key_encipherment()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        leaf_builder
            .append_extension(&ExtendedKeyUsage::new().server_auth().build().unwrap())
            .unwrap();
        let san = {
            let ctx = leaf_builder.x509v3_context(Some(&ca_cert), None);
            SubjectAlternativeName::new()
                .dns("localhost")
                .ip("127.0.0.1")
                .build(&ctx)
                .unwrap()
        };
        leaf_builder.append_extension(&san).unwrap();
        leaf_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let leaf_cert = leaf_builder.build();

        let cert_pem = leaf_cert.to_pem().unwrap();
        let key_pem = leaf_key.private_key_to_pem_pkcs8().unwrap();

        let cert_file = TempFileGuard::in_temp("leaf_cert.pem");
        let key_file = TempFileGuard::in_temp("leaf_key.pem");
        std::fs::write(cert_file.path(), &cert_pem).unwrap();
        std::fs::write(key_file.path(), &key_pem).unwrap();

        Self {
            ca_pem,
            leaf_cert,
            leaf_key,
            cert_file,
            key_file,
        }
    }

    pub fn tls_config(&self) -> TlsConfig {
        TlsConfig::default()
            .with_system_root_certs(false)
            .with_extra_root_cert_pem(self.ca_pem.clone())
    }

    pub fn cert_path(&self) -> &Path {
        self.cert_file.path()
    }

    pub fn key_path(&self) -> &Path {
        self.key_file.path()
    }

    pub fn build_acceptor(&self, alpn_proto: &'static [u8]) -> SslAcceptor {
        let mut b = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        b.set_certificate(&self.leaf_cert).unwrap();
        b.set_private_key(&self.leaf_key).unwrap();
        // 允许非阻塞模式下安全执行部分写与缓冲区复用
        b.set_mode(SslMode::ENABLE_PARTIAL_WRITE | SslMode::ACCEPT_MOVING_WRITE_BUFFER);
        b.set_alpn_select_callback(move |_ssl, client_protos| {
            let mut i = 0;
            while i < client_protos.len() {
                let len = client_protos[i] as usize;
                let proto = &client_protos[i + 1..i + 1 + len];
                if proto == alpn_proto {
                    return Ok(alpn_proto);
                }
                i += 1 + len;
            }
            Err(AlpnError::NOACK)
        });
        b.build()
    }
}

/// 生成确定性伪随机载荷（用于验证落盘字节完整性并避免底层存储稀疏页压缩失真）。
pub fn make_payload(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut out = vec![0u8; len];
    let mut i = 0usize;
    while i + 8 <= len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let v = x.wrapping_add(i as u64);
        out[i..i + 8].copy_from_slice(&v.to_le_bytes());
        i += 8;
    }
    while i < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out[i] = (x as u8).wrapping_add(i as u8);
        i += 1;
    }
    out
}

/// 解析 RFC 9110 单区间 `Range: bytes=start-end` 请求头。
pub fn parse_range_header(val: &str, total: usize) -> Option<(usize, usize)> {
    let rest = val.trim().strip_prefix("bytes=")?;
    let (s, e) = rest.split_once('-')?;
    let start: usize = s.trim().parse().ok()?;
    let end: usize = if e.trim().is_empty() {
        total.checked_sub(1)?
    } else {
        e.trim().parse().ok()?
    };
    if start <= end && end < total {
        Some((start, end))
    } else {
        None
    }
}
