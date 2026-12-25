//! RFC 9113 HTTP/2 帧头与全帧类型编解码层。

use super::H2Error;

/// RFC 9113 §3.4 客户端连接前言（24 字节）。
pub const CLIENT_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// HTTP/2 帧头固定长度（9 字节）。
pub const FRAME_HEADER_LEN: usize = 9;

/// RFC 9113 默认最小最大帧负载大小（16,384 字节）。
pub const DEFAULT_MAX_FRAME_SIZE: u32 = 16_384;
/// RFC 9113 允许的最大帧负载上限（2^24 - 1 = 16,777,215 字节）。
pub const MAX_ALLOWED_FRAME_SIZE: u32 = 16_777_215;
/// RFC 9113 流控窗口硬上限（2^31 - 1）。
pub const MAX_FLOW_CONTROL_WINDOW: u32 = 0x7FFF_FFFF;

// 帧类型常量（RFC 9113 §6）
pub const FRAME_DATA: u8 = 0x0;
pub const FRAME_HEADERS: u8 = 0x1;
pub const FRAME_PRIORITY: u8 = 0x2;
pub const FRAME_RST_STREAM: u8 = 0x3;
pub const FRAME_SETTINGS: u8 = 0x4;
pub const FRAME_PUSH_PROMISE: u8 = 0x5;
pub const FRAME_PING: u8 = 0x6;
pub const FRAME_GOAWAY: u8 = 0x7;
pub const FRAME_WINDOW_UPDATE: u8 = 0x8;
pub const FRAME_CONTINUATION: u8 = 0x9;

// 标志位常量
pub const FLAG_END_STREAM: u8 = 0x01;
pub const FLAG_ACK: u8 = 0x01;
pub const FLAG_END_HEADERS: u8 = 0x04;
pub const FLAG_PADDED: u8 = 0x08;
pub const FLAG_PRIORITY: u8 = 0x20;

// SETTINGS 参数 ID（RFC 9113 §6.5.2）
pub const SETTINGS_HEADER_TABLE_SIZE: u16 = 0x1;
pub const SETTINGS_ENABLE_PUSH: u16 = 0x2;
pub const SETTINGS_MAX_CONCURRENT_STREAMS: u16 = 0x3;
pub const SETTINGS_INITIAL_WINDOW_SIZE: u16 = 0x4;
pub const SETTINGS_MAX_FRAME_SIZE: u16 = 0x5;
pub const SETTINGS_MAX_HEADER_LIST_SIZE: u16 = 0x6;

/// HTTP/2 标准错误码（RFC 9113 §7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ErrorCode {
    NoError = 0x0,
    ProtocolError = 0x1,
    InternalError = 0x2,
    FlowControlError = 0x3,
    SettingsTimeout = 0x4,
    StreamClosed = 0x5,
    FrameSizeError = 0x6,
    RefusedStream = 0x7,
    Cancel = 0x8,
    CompressionError = 0x9,
    ConnectError = 0xa,
    EnhanceYourCalm = 0xb,
    InadequateSecurity = 0xc,
    Http11Required = 0xd,
}

impl ErrorCode {
    /// 从原始 32 位错误码转换（未知错误码保留 u32 供诊断）。
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0x0 => Self::NoError,
            0x1 => Self::ProtocolError,
            0x2 => Self::InternalError,
            0x3 => Self::FlowControlError,
            0x4 => Self::SettingsTimeout,
            0x5 => Self::StreamClosed,
            0x6 => Self::FrameSizeError,
            0x7 => Self::RefusedStream,
            0x8 => Self::Cancel,
            0x9 => Self::CompressionError,
            0xa => Self::ConnectError,
            0xb => Self::EnhanceYourCalm,
            0xc => Self::InadequateSecurity,
            0xd => Self::Http11Required,
            _ => return None,
        })
    }
}

/// 9 字节 HTTP/2 帧头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub length: u32,
    pub frame_type: u8,
    pub flags: u8,
    pub stream_id: u32,
}

impl FrameHeader {
    /// 解析 9 字节帧头。
    #[inline]
    pub fn parse(raw: &[u8; FRAME_HEADER_LEN]) -> Self {
        let length = ((raw[0] as u32) << 16) | ((raw[1] as u32) << 8) | (raw[2] as u32);
        let frame_type = raw[3];
        let flags = raw[4];
        let stream_id =
            u32::from_be_bytes([raw[5], raw[6], raw[7], raw[8]]) & 0x7FFF_FFFF;
        Self {
            length,
            frame_type,
            flags,
            stream_id,
        }
    }

    /// 序列化 9 字节帧头并追加至 `dst`。
    #[inline]
    pub fn encode(&self, dst: &mut Vec<u8>) {
        dst.push(((self.length >> 16) & 0xFF) as u8);
        dst.push(((self.length >> 8) & 0xFF) as u8);
        dst.push((self.length & 0xFF) as u8);
        dst.push(self.frame_type);
        dst.push(self.flags);
        dst.extend_from_slice(&(self.stream_id & 0x7FFF_FFFF).to_be_bytes());
    }
}

/// 单条 SETTINGS 参数键值对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingParam {
    pub id: u16,
    pub value: u32,
}

/// 解析后的入站 HTTP/2 帧（零拷贝引用原始输入切片）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame<'a> {
    Data {
        stream_id: u32,
        /// 去除了 Padding 之后的实际应用负载
        data: &'a [u8],
        /// 原始帧长度（包含 Pad Length 字段与 Padding，用于 RFC 9113 §6.9.1 流量控制计费）
        flow_len: u32,
        end_stream: bool,
    },
    Headers {
        stream_id: u32,
        header_block_fragment: &'a [u8],
        end_stream: bool,
        end_headers: bool,
    },
    Priority {
        stream_id: u32,
    },
    RstStream {
        stream_id: u32,
        error_code: u32,
    },
    Settings {
        ack: bool,
        params: Vec<SettingParam>,
    },
    Ping {
        ack: bool,
        opaque_data: [u8; 8],
    },
    GoAway {
        last_stream_id: u32,
        error_code: u32,
        debug_data: &'a [u8],
    },
    WindowUpdate {
        stream_id: u32,
        increment: u32,
    },
    Continuation {
        stream_id: u32,
        header_block_fragment: &'a [u8],
        end_headers: bool,
    },
    /// RFC 9113 §5.5：扩展/未知帧类型在非 CONTINUATION 状态下应忽略
    Unknown {
        frame_type: u8,
        stream_id: u32,
    },
}

/// 根据帧头与完整负载切片解析入站帧并执行 RFC 9113 语法/尺寸校验。
pub fn parse_frame<'a>(header: FrameHeader, payload: &'a [u8]) -> Result<Frame<'a>, H2Error> {
    debug_assert_eq!(header.length as usize, payload.len());
    let sid = header.stream_id;

    match header.frame_type {
        FRAME_DATA => {
            if sid == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "DATA 帧的 stream_id 不能为 0",
                ));
            }
            let data = strip_padding(payload, (header.flags & FLAG_PADDED) != 0)?;
            Ok(Frame::Data {
                stream_id: sid,
                data,
                flow_len: header.length,
                end_stream: (header.flags & FLAG_END_STREAM) != 0,
            })
        }
        FRAME_HEADERS => {
            if sid == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "HEADERS 帧的 stream_id 不能为 0",
                ));
            }
            let mut slice = strip_padding(payload, (header.flags & FLAG_PADDED) != 0)?;
            if (header.flags & FLAG_PRIORITY) != 0 {
                if slice.len() < 5 {
                    return Err(H2Error::Protocol(
                        ErrorCode::FrameSizeError,
                        "带 PRIORITY 标志的 HEADERS 帧长度不足 5 字节",
                    ));
                }
                let dep = u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]) & 0x7FFF_FFFF;
                if dep == sid {
                    return Err(H2Error::Protocol(
                        ErrorCode::ProtocolError,
                        "HEADERS 帧不能依赖自身流 ID",
                    ));
                }
                slice = &slice[5..];
            }
            Ok(Frame::Headers {
                stream_id: sid,
                header_block_fragment: slice,
                end_stream: (header.flags & FLAG_END_STREAM) != 0,
                end_headers: (header.flags & FLAG_END_HEADERS) != 0,
            })
        }
        FRAME_PRIORITY => {
            if sid == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "PRIORITY 帧的 stream_id 不能为 0",
                ));
            }
            if payload.len() != 5 {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "PRIORITY 帧长度必须为 5 字节",
                ));
            }
            Ok(Frame::Priority { stream_id: sid })
        }
        FRAME_RST_STREAM => {
            if sid == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "RST_STREAM 帧的 stream_id 不能为 0",
                ));
            }
            if payload.len() != 4 {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "RST_STREAM 帧长度必须为 4 字节",
                ));
            }
            let error_code = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
            Ok(Frame::RstStream {
                stream_id: sid,
                error_code,
            })
        }
        FRAME_SETTINGS => {
            if sid != 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "SETTINGS 帧的 stream_id 必须为 0",
                ));
            }
            let ack = (header.flags & FLAG_ACK) != 0;
            if ack {
                if !payload.is_empty() {
                    return Err(H2Error::Protocol(
                        ErrorCode::FrameSizeError,
                        "SETTINGS ACK 帧负载必须为空",
                    ));
                }
                return Ok(Frame::Settings {
                    ack: true,
                    params: Vec::new(),
                });
            }
            if !payload.len().is_multiple_of(6) {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "SETTINGS 帧负载长度必须为 6 的整数倍",
                ));
            }
            let mut params = Vec::with_capacity(payload.len() / 6);
            for chunk in payload.as_chunks::<6>().0 {
                let id = u16::from_be_bytes([chunk[0], chunk[1]]);
                let value = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
                match id {
                    SETTINGS_ENABLE_PUSH if value > 1 => {
                        return Err(H2Error::Protocol(
                            ErrorCode::ProtocolError,
                            "SETTINGS_ENABLE_PUSH 仅允许 0 或 1",
                        ));
                    }
                    SETTINGS_INITIAL_WINDOW_SIZE if value > MAX_FLOW_CONTROL_WINDOW => {
                        return Err(H2Error::Protocol(
                            ErrorCode::FlowControlError,
                            "SETTINGS_INITIAL_WINDOW_SIZE 超出 2^31-1 上限",
                        ));
                    }
                    SETTINGS_MAX_FRAME_SIZE
                        if !(DEFAULT_MAX_FRAME_SIZE..=MAX_ALLOWED_FRAME_SIZE).contains(&value) =>
                    {
                        return Err(H2Error::Protocol(
                            ErrorCode::ProtocolError,
                            "SETTINGS_MAX_FRAME_SIZE 必须在 [16384, 16777215] 范围内",
                        ));
                    }
                    _ => {}
                }
                params.push(SettingParam { id, value });
            }
            Ok(Frame::Settings { ack: false, params })
        }
        FRAME_PUSH_PROMISE => Err(H2Error::Protocol(
            ErrorCode::ProtocolError,
            "客户端已禁用服务端推送（ENABLE_PUSH = 0），拒绝 PUSH_PROMISE 帧",
        )),
        FRAME_PING => {
            if sid != 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "PING 帧的 stream_id 必须为 0",
                ));
            }
            if payload.len() != 8 {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "PING 帧长度必须为 8 字节",
                ));
            }
            let mut opaque_data = [0u8; 8];
            opaque_data.copy_from_slice(payload);
            Ok(Frame::Ping {
                ack: (header.flags & FLAG_ACK) != 0,
                opaque_data,
            })
        }
        FRAME_GOAWAY => {
            if sid != 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "GOAWAY 帧的 stream_id 必须为 0",
                ));
            }
            if payload.len() < 8 {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "GOAWAY 帧长度不能小于 8 字节",
                ));
            }
            let last_stream_id =
                u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7FFF_FFFF;
            let error_code = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            Ok(Frame::GoAway {
                last_stream_id,
                error_code,
                debug_data: &payload[8..],
            })
        }
        FRAME_WINDOW_UPDATE => {
            if payload.len() != 4 {
                return Err(H2Error::Protocol(
                    ErrorCode::FrameSizeError,
                    "WINDOW_UPDATE 帧长度必须为 4 字节",
                ));
            }
            let increment =
                u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & 0x7FFF_FFFF;
            if increment == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "WINDOW_UPDATE 增量不能为 0",
                ));
            }
            Ok(Frame::WindowUpdate {
                stream_id: sid,
                increment,
            })
        }
        FRAME_CONTINUATION => {
            if sid == 0 {
                return Err(H2Error::Protocol(
                    ErrorCode::ProtocolError,
                    "CONTINUATION 帧的 stream_id 不能为 0",
                ));
            }
            Ok(Frame::Continuation {
                stream_id: sid,
                header_block_fragment: payload,
                end_headers: (header.flags & FLAG_END_HEADERS) != 0,
            })
        }
        other => Ok(Frame::Unknown {
            frame_type: other,
            stream_id: sid,
        }),
    }
}

fn strip_padding(payload: &[u8], padded: bool) -> Result<&[u8], H2Error> {
    if !padded {
        return Ok(payload);
    }
    if payload.is_empty() {
        return Err(H2Error::Protocol(
            ErrorCode::FrameSizeError,
            "带 PADDED 标志的帧缺少 Pad Length 字节",
        ));
    }
    let pad_len = payload[0] as usize;
    if 1 + pad_len > payload.len() {
        return Err(H2Error::Protocol(
            ErrorCode::ProtocolError,
            "帧 Padding 长度大于可用负载长度",
        ));
    }
    Ok(&payload[1..payload.len() - pad_len])
}

// ───────────────────────── 出站帧编码辅助 ─────────────────────────

/// 写入 SETTINGS 帧（支持参数帧与 ACK 帧）。
pub fn write_settings_frame(dst: &mut Vec<u8>, params: &[SettingParam], ack: bool) {
    let hdr = FrameHeader {
        length: if ack { 0 } else { (params.len() * 6) as u32 },
        frame_type: FRAME_SETTINGS,
        flags: if ack { FLAG_ACK } else { 0 },
        stream_id: 0,
    };
    hdr.encode(dst);
    if !ack {
        for p in params {
            dst.extend_from_slice(&p.id.to_be_bytes());
            dst.extend_from_slice(&p.value.to_be_bytes());
        }
    }
}

/// 写入 WINDOW_UPDATE 帧（`stream_id = 0` 表示连接级，非 0 表示流级）。
pub fn write_window_update_frame(dst: &mut Vec<u8>, stream_id: u32, increment: u32) {
    debug_assert!(increment > 0 && increment <= MAX_FLOW_CONTROL_WINDOW);
    let hdr = FrameHeader {
        length: 4,
        frame_type: FRAME_WINDOW_UPDATE,
        flags: 0,
        stream_id,
    };
    hdr.encode(dst);
    dst.extend_from_slice(&(increment & 0x7FFF_FFFF).to_be_bytes());
}

/// 写入 PING 帧（`ack = true` 用于回送 PING ACK）。
pub fn write_ping_frame(dst: &mut Vec<u8>, opaque_data: [u8; 8], ack: bool) {
    let hdr = FrameHeader {
        length: 8,
        frame_type: FRAME_PING,
        flags: if ack { FLAG_ACK } else { 0 },
        stream_id: 0,
    };
    hdr.encode(dst);
    dst.extend_from_slice(&opaque_data);
}

/// 写入 RST_STREAM 帧。
pub fn write_rst_stream_frame(dst: &mut Vec<u8>, stream_id: u32, error_code: ErrorCode) {
    let hdr = FrameHeader {
        length: 4,
        frame_type: FRAME_RST_STREAM,
        flags: 0,
        stream_id,
    };
    hdr.encode(dst);
    dst.extend_from_slice(&(error_code as u32).to_be_bytes());
}

/// 写入 GOAWAY 帧。
pub fn write_goaway_frame(
    dst: &mut Vec<u8>,
    last_stream_id: u32,
    error_code: ErrorCode,
    debug_data: &[u8],
) {
    let hdr = FrameHeader {
        length: (8 + debug_data.len()) as u32,
        frame_type: FRAME_GOAWAY,
        flags: 0,
        stream_id: 0,
    };
    hdr.encode(dst);
    dst.extend_from_slice(&(last_stream_id & 0x7FFF_FFFF).to_be_bytes());
    dst.extend_from_slice(&(error_code as u32).to_be_bytes());
    dst.extend_from_slice(debug_data);
}

/// 写入 HEADERS 帧，若 `header_block` 超出 `max_frame_size` 则自动拆分为 HEADERS + CONTINUATION 序列。
pub fn write_headers_frames(
    dst: &mut Vec<u8>,
    stream_id: u32,
    header_block: &[u8],
    end_stream: bool,
    max_frame_size: u32,
) {
    let chunk_limit = (max_frame_size as usize).max(DEFAULT_MAX_FRAME_SIZE as usize);
    if header_block.len() <= chunk_limit {
        let mut flags = FLAG_END_HEADERS;
        if end_stream {
            flags |= FLAG_END_STREAM;
        }
        FrameHeader {
            length: header_block.len() as u32,
            frame_type: FRAME_HEADERS,
            flags,
            stream_id,
        }
        .encode(dst);
        dst.extend_from_slice(header_block);
        return;
    }

    let mut chunks = header_block.chunks(chunk_limit).peekable();
    let mut is_first = true;
    while let Some(chunk) = chunks.next() {
        let is_last = chunks.peek().is_none();
        if is_first {
            is_first = false;
            let mut flags = 0u8;
            if end_stream {
                flags |= FLAG_END_STREAM;
            }
            if is_last {
                flags |= FLAG_END_HEADERS;
            }
            FrameHeader {
                length: chunk.len() as u32,
                frame_type: FRAME_HEADERS,
                flags,
                stream_id,
            }
            .encode(dst);
            dst.extend_from_slice(chunk);
        } else {
            FrameHeader {
                length: chunk.len() as u32,
                frame_type: FRAME_CONTINUATION,
                flags: if is_last { FLAG_END_HEADERS } else { 0 },
                stream_id,
            }
            .encode(dst);
            dst.extend_from_slice(chunk);
        }
    }
}

/// 写入 DATA 帧（用于测试或服务端/客户端扩展）。
pub fn write_data_frame(dst: &mut Vec<u8>, stream_id: u32, data: &[u8], end_stream: bool) {
    FrameHeader {
        length: data.len() as u32,
        frame_type: FRAME_DATA,
        flags: if end_stream { FLAG_END_STREAM } else { 0 },
        stream_id,
    }
    .encode(dst);
    dst.extend_from_slice(data);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_codec_roundtrip_and_continuation_splitting() {
        // 1. SETTINGS 往返
        let mut wire = Vec::new();
        let params = [
            SettingParam {
                id: SETTINGS_ENABLE_PUSH,
                value: 0,
            },
            SettingParam {
                id: SETTINGS_INITIAL_WINDOW_SIZE,
                value: 4 * 1024 * 1024,
            },
        ];
        write_settings_frame(&mut wire, &params, false);
        let hdr = FrameHeader::parse(wire[..9].try_into().unwrap());
        let parsed = parse_frame(hdr, &wire[9..]).unwrap();
        assert_eq!(
            parsed,
            Frame::Settings {
                ack: false,
                params: params.to_vec()
            }
        );

        // 2. 超大 HEADERS 自动拆分为 HEADERS + CONTINUATION
        let big_block = vec![0x42u8; 20_000];
        let mut hwire = Vec::new();
        write_headers_frames(&mut hwire, 3, &big_block, true, DEFAULT_MAX_FRAME_SIZE);
        let h1 = FrameHeader::parse(hwire[..9].try_into().unwrap());
        assert_eq!(h1.frame_type, FRAME_HEADERS);
        assert_eq!(h1.length, DEFAULT_MAX_FRAME_SIZE);
        assert_eq!(h1.flags & FLAG_END_HEADERS, 0);
        assert_ne!(h1.flags & FLAG_END_STREAM, 0);

        let offset2 = 9 + h1.length as usize;
        let h2 = FrameHeader::parse(hwire[offset2..offset2 + 9].try_into().unwrap());
        assert_eq!(h2.frame_type, FRAME_CONTINUATION);
        assert_eq!(h2.stream_id, 3);
        assert_eq!(h2.length, 20_000 - DEFAULT_MAX_FRAME_SIZE);
        assert_ne!(h2.flags & FLAG_END_HEADERS, 0);
    }

    #[test]
    fn frame_parser_enforces_rfc9113_validation() {
        // PADDED DATA 剥离填充但保留 flow_len
        let padded_payload = [3u8, b'a', b'b', 0, 0, 0];
        let hdr = FrameHeader {
            length: padded_payload.len() as u32,
            frame_type: FRAME_DATA,
            flags: FLAG_PADDED | FLAG_END_STREAM,
            stream_id: 1,
        };
        let frame = parse_frame(hdr, &padded_payload).unwrap();
        assert_eq!(
            frame,
            Frame::Data {
                stream_id: 1,
                data: b"ab",
                flow_len: 6,
                end_stream: true
            }
        );

        // WINDOW_UPDATE increment == 0 非法
        let wu_zero = FrameHeader {
            length: 4,
            frame_type: FRAME_WINDOW_UPDATE,
            flags: 0,
            stream_id: 0,
        };
        assert!(parse_frame(wu_zero, &[0, 0, 0, 0]).is_err());

        // PUSH_PROMISE 必须被拒绝
        let pp = FrameHeader {
            length: 4,
            frame_type: FRAME_PUSH_PROMISE,
            flags: 0,
            stream_id: 1,
        };
        assert!(parse_frame(pp, &[0, 0, 0, 2]).is_err());
    }
}
