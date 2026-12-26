//! 协议作用域掩码、编译目标协议与 HTTP/2 / HTTP/3 伪头部类型定义。

use std::collections::HashSet;
use std::ops::{BitAnd, BitOr, BitOrAssign};

use bytes::Bytes;

/// 协议作用域位掩码（支持按位组合）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Proto(u8);

impl Proto {
    pub const NONE: Self = Self(0);
    pub const H11: Self = Self(0b001);
    pub const H2: Self = Self(0b010);
    pub const H3: Self = Self(0b100);
    pub const H2_H3: Self = Self(0b110);
    pub const ALL: Self = Self(0b111);

    /// 返回底层位掩码原始值（仅低 3 位有效）。
    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// 从底层位掩码恢复（自动掩码至有效位范围）。
    #[inline]
    pub const fn from_bits_truncate(bits: u8) -> Self {
        Self(bits & Self::ALL.0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl BitOr for Proto {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Proto {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Proto {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

/// 编译时的单一目标传输协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetProto {
    H11,
    H2,
    H3,
}

impl TargetProto {
    #[inline]
    pub const fn as_mask(self) -> Proto {
        match self {
            Self::H11 => Proto::H11,
            Self::H2 => Proto::H2,
            Self::H3 => Proto::H3,
        }
    }
}

/// HTTP/2 与 HTTP/3 的伪头部类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pseudo {
    Method,
    Authority,
    Scheme,
    Path,
    Protocol,
}

impl Pseudo {
    /// 标准 GET 请求必需的 4 个伪头部（默认顺序）。
    pub(crate) const REQUIRED_REQUEST_PSEUDOS: [Self; 4] =
        [Self::Method, Self::Authority, Self::Scheme, Self::Path];

    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Method => ":method",
            Self::Authority => ":authority",
            Self::Scheme => ":scheme",
            Self::Path => ":path",
            Self::Protocol => ":protocol",
        }
    }

    /// 供断点元数据文本序列化使用的稳定短标识。
    #[inline]
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::Method => "method",
            Self::Authority => "authority",
            Self::Scheme => "scheme",
            Self::Path => "path",
            Self::Protocol => "protocol",
        }
    }

    /// 从稳定短标识反序列化伪头部类型。
    #[inline]
    pub(crate) fn from_token(s: &str) -> Option<Self> {
        match s {
            "method" => Some(Self::Method),
            "authority" => Some(Self::Authority),
            "scheme" => Some(Self::Scheme),
            "path" => Some(Self::Path),
            "protocol" => Some(Self::Protocol),
            _ => None,
        }
    }
}

/// 编译期上下文中提供的伪头部值（主要用于 H2/H3 底层编码器）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PseudoValues {
    pub method: Option<Bytes>,
    pub authority: Option<Bytes>,
    pub scheme: Option<Bytes>,
    pub path: Option<Bytes>,
    pub protocol: Option<Bytes>,
}

impl PseudoValues {
    pub fn get(&self, pseudo: Pseudo) -> Option<&Bytes> {
        match pseudo {
            Pseudo::Method => self.method.as_ref(),
            Pseudo::Authority => self.authority.as_ref(),
            Pseudo::Scheme => self.scheme.as_ref(),
            Pseudo::Path => self.path.as_ref(),
            Pseudo::Protocol => self.protocol.as_ref(),
        }
    }
}

/// 保持首次出现顺序去重伪头部列表。
pub(crate) fn dedup_preserve_order(iter: impl IntoIterator<Item = Pseudo>) -> Vec<Pseudo> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in iter {
        if seen.insert(item) {
            out.push(item);
        }
    }
    out
}

/// 按伪头部顺序从上下文解析具体伪头部字节对。
pub(crate) fn resolve_pseudos(order: &[Pseudo], values: &PseudoValues) -> Vec<(Pseudo, Bytes)> {
    let mut out = Vec::with_capacity(order.len());
    for &p in order {
        if let Some(val) = values.get(p) {
            out.push((p, val.clone()));
        }
    }
    out
}
