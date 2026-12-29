//! 错误可重试性分类与指数退避计算纯函数。

use std::time::Duration;

use crate::pure::error::{PureError, PureTransportError};
use crate::transport::header_praser::HeaderError;

/// 重试指数退避最大等待上限（5 秒）。
pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// 错误可恢复性分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// 确定性不可重试错误（如文件 I/O 错误、校验器不匹配、4xx 非 408/429、协议构造错误）
    Fatal,
    /// 瞬断或可恢复错误（如网络超时、连接重置、5xx、408/429）
    Retryable,
}

/// 纯函数判定错误是否属于确定性致命错误。
///
/// 在原 `worker::is_fatal_non_retryable` 基础上，进一步将所有结构化 [`crate::pure::error::RedirectError`]
/// （含 `MissingLocation` / `InvalidLocation` / `TooManyInterim1xx` / `MaxRedirect`）、
/// [`PureError::RetriesExhausted`] 与 [`PureError::TaskCancelled`] 明确归为不可重试致命错误。
pub fn classify_error(err: &PureError) -> ErrorClass {
    let fatal = match err {
        PureError::ValidatorMismatch
        | PureError::Io(_)
        | PureError::InvalidUrl { .. }
        | PureError::RetriesExhausted { .. }
        | PureError::TaskCancelled => true,
        PureError::Transport(te) => match te {
            PureTransportError::Header(header_err) => match header_err {
                HeaderError::ValidatorMismatch
                | HeaderError::ContentRangeMismatch { .. }
                | HeaderError::InvalidValue(_)
                | HeaderError::NoExist(_)
                | HeaderError::Duplicate(_) => true,
                HeaderError::RangeRejected(code) | HeaderError::UnexpectedStatus(code) => {
                    (400..500).contains(code) && !matches!(code, 408 | 429)
                }
            },
            PureTransportError::HeaderDsl(_)
            | PureTransportError::Redirect(_)
            | PureTransportError::HeadTooLarge
            | PureTransportError::InvalidUrl(_)
            | PureTransportError::TlsFatal(_)
            | PureTransportError::ProtocolFatal(_) => true,
            PureTransportError::H1(_)
            | PureTransportError::H2(_)
            | PureTransportError::H3(_)
            | PureTransportError::Tls(_)
            | PureTransportError::Chunked(_)
            | PureTransportError::Dns(_)
            | PureTransportError::Connect(_)
            | PureTransportError::Cookie(_) => false,
        },
        PureError::UnexpectedEof { .. }
        | PureError::Timeout { .. }
        | PureError::TooSlow => false,
    };

    if fatal {
        ErrorClass::Fatal
    } else {
        ErrorClass::Retryable
    }
}

/// 计算单段重试的指数退避时长（带确定性微抖动，上限 [`MAX_RETRY_BACKOFF`]）。
pub fn compute_retry_backoff(base: Duration, retry_index: usize, seed: usize) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let factor = 1u32 << retry_index.min(5);
    let exp = base.saturating_mul(factor);
    let jitter_ms = ((seed.wrapping_mul(37) ^ retry_index.wrapping_mul(17)) % 50) as u64;
    exp.saturating_add(Duration::from_millis(jitter_ms))
        .min(MAX_RETRY_BACKOFF)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::error::{PureIoError, RedirectError};
    use std::io;

    #[test]
    fn classify_fatal_vs_retryable_errors() {
        assert_eq!(
            classify_error(&PureError::ValidatorMismatch),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::Io(PureIoError::new(
                io::ErrorKind::PermissionDenied,
                "denied"
            ))),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::from(HeaderError::RangeRejected(403))),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::from(RedirectError::MissingLocation)),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::from(RedirectError::InvalidLocation("bad".into()))),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::from(RedirectError::TooManyInterim1xx(16))),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::from(RedirectError::MaxRedirect(10))),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::RetriesExhausted {
                start: 0,
                end: 4096,
                last_error: "timeout".into(),
            }),
            ErrorClass::Fatal
        );
        assert_eq!(
            classify_error(&PureError::from(HeaderError::RangeRejected(429))),
            ErrorClass::Retryable
        );
        assert_eq!(
            classify_error(&PureError::from(HeaderError::UnexpectedStatus(503))),
            ErrorClass::Retryable
        );
        assert_eq!(
            classify_error(&PureError::Timeout { stage: "read" }),
            ErrorClass::Retryable
        );
    }

    #[test]
    fn backoff_grows_exponentially_and_caps_at_5s() {
        assert_eq!(compute_retry_backoff(Duration::ZERO, 0, 1), Duration::ZERO);
        let d0 = compute_retry_backoff(Duration::from_millis(200), 0, 0);
        let d1 = compute_retry_backoff(Duration::from_millis(200), 1, 0);
        let d5 = compute_retry_backoff(Duration::from_millis(200), 5, 0);
        assert!(d0 >= Duration::from_millis(200) && d0 < Duration::from_millis(250));
        assert!(d1 >= Duration::from_millis(400) && d1 < Duration::from_millis(450));
        assert_eq!(d5, MAX_RETRY_BACKOFF);
    }
}
