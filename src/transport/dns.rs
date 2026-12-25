//! 基于 `compio::net::ToSocketAddrsAsync` 的默认异步 DNS 解析实现。

use std::io;
use std::net::SocketAddr;

use compio::net::ToSocketAddrsAsync;

use super::interface::DNS;

/// 使用操作系统异步解析接口（Windows `GetAddrInfoExW` / Unix 线程池解析）的默认 DNS 解析器。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDns;

impl DNS for SystemDns {
    type Error = io::Error;

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, Self::Error> {
        let clean_host = crate::transport::tls::strip_host_brackets(host);
        let addrs = (clean_host, port).to_socket_addrs_async().await?;
        let list: Vec<SocketAddr> = addrs.collect();
        if list.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("DNS 未解析出任何地址: {host}:{port}"),
            ));
        }
        Ok(list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv6Addr};

    #[compio::test]
    async fn system_dns_resolves_bracketed_ipv6_literal() {
        let addrs = SystemDns.resolve("[::1]", 8080).await.unwrap();
        assert!(
            addrs
                .iter()
                .any(|a| a.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST) && a.port() == 8080),
            "期望成功解析带方括号的 IPv6 字面量 [::1]:8080，实际: {addrs:?}"
        );
    }
}
