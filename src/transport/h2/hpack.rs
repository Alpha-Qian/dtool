//! RFC 7541 完整 HPACK 头部压缩编解码器（静态表 61 项 + FIFO 动态表 + 整数前缀编解码）。

use std::collections::VecDeque;

use super::H2Error;
use super::huffman::{huffman_decode_into, huffman_encode, huffman_encoded_len};

/// 默认 HPACK 动态表上限（RFC 9113 默认 4096 字节）
pub const DEFAULT_HEADER_TABLE_SIZE: usize = 4096;
/// 解码单次头部块允许的最大总字节数（防止 HPACK Bomb 攻击）
pub const DEFAULT_MAX_HEADER_LIST_SIZE: usize = 256 * 1024;
/// RFC 7541 §4.1 每条动态表记录的固定开销（32 字节）
const DYNAMIC_ENTRY_OVERHEAD: usize = 32;
/// 解码临时缓冲保留的容量上限（超出后按需回缩，避免偶发超大头部长期占用内存）
const SCRATCH_SHRINK_THRESHOLD: usize = 16 * 1024;
const SCRATCH_RETAIN_CAP: usize = 4096;

/// RFC 7541 附录 A 完整 61 项静态表（对外索引为 1..=61）。
const STATIC_TABLE: [(&[u8], &[u8]); 61] = [
    (b":authority", b""),                        // 1
    (b":method", b"GET"),                        // 2
    (b":method", b"POST"),                       // 3
    (b":path", b"/"),                            // 4
    (b":path", b"/index.html"),                  // 5
    (b":scheme", b"http"),                       // 6
    (b":scheme", b"https"),                      // 7
    (b":status", b"200"),                        // 8
    (b":status", b"204"),                        // 9
    (b":status", b"206"),                        // 10
    (b":status", b"304"),                        // 11
    (b":status", b"400"),                        // 12
    (b":status", b"404"),                        // 13
    (b":status", b"500"),                        // 14
    (b"accept-charset", b""),                    // 15
    (b"accept-encoding", b"gzip, deflate"),      // 16
    (b"accept-language", b""),                   // 17
    (b"accept-ranges", b""),                     // 18
    (b"accept", b""),                            // 19
    (b"access-control-allow-origin", b""),       // 20
    (b"age", b""),                               // 21
    (b"allow", b""),                             // 22
    (b"authorization", b""),                     // 23
    (b"cache-control", b""),                     // 24
    (b"content-disposition", b""),               // 25
    (b"content-encoding", b""),                  // 26
    (b"content-language", b""),                  // 27
    (b"content-length", b""),                    // 28
    (b"content-location", b""),                  // 29
    (b"content-range", b""),                     // 30
    (b"content-type", b""),                      // 31
    (b"cookie", b""),                            // 32
    (b"date", b""),                              // 33
    (b"etag", b""),                              // 34
    (b"expect", b""),                            // 35
    (b"expires", b""),                           // 36
    (b"from", b""),                              // 37
    (b"host", b""),                              // 38
    (b"if-match", b""),                          // 39
    (b"if-modified-since", b""),                 // 40
    (b"if-none-match", b""),                     // 41
    (b"if-range", b""),                          // 42
    (b"if-unmodified-since", b""),               // 43
    (b"last-modified", b""),                     // 44
    (b"link", b""),                              // 45
    (b"location", b""),                          // 46
    (b"max-forwards", b""),                      // 47
    (b"proxy-authenticate", b""),                // 48
    (b"proxy-authorization", b""),               // 49
    (b"range", b""),                             // 50
    (b"referer", b""),                           // 51
    (b"refresh", b""),                           // 52
    (b"retry-after", b""),                       // 53
    (b"server", b""),                            // 54
    (b"set-cookie", b""),                        // 55
    (b"strict-transport-security", b""),         // 56
    (b"transfer-encoding", b""),                 // 57
    (b"user-agent", b""),                        // 58
    (b"vary", b""),                              // 59
    (b"via", b""),                               // 60
    (b"www-authenticate", b""),                  // 61
];

/// 单条 HPACK 动态表记录：将 `name` 与 `value` 合并存放在单次精确分配的 `Box<[u8]>` 中，
/// 消除双重堆分配与冗余容量浪费。
#[derive(Debug, Clone)]
struct DynamicEntry {
    buf: Box<[u8]>,
    name_len: usize,
}

impl DynamicEntry {
    fn new(name: &[u8], value: &[u8]) -> Self {
        let mut combined = Vec::with_capacity(name.len() + value.len());
        combined.extend_from_slice(name);
        combined.extend_from_slice(value);
        Self {
            buf: combined.into_boxed_slice(),
            name_len: name.len(),
        }
    }

    #[inline]
    fn name(&self) -> &[u8] {
        &self.buf[..self.name_len]
    }

    #[inline]
    fn value(&self) -> &[u8] {
        &self.buf[self.name_len..]
    }

    #[inline]
    fn entry_size(&self) -> usize {
        self.buf.len().saturating_add(DYNAMIC_ENTRY_OVERHEAD)
    }
}

/// HPACK 动态表（FIFO 队列：最新插入项位于前端索引 62）。
#[derive(Debug, Clone)]
struct DynamicTable {
    entries: VecDeque<DynamicEntry>,
    current_size: usize,
    max_size: usize,
    protocol_max_size: usize,
}

impl DynamicTable {
    fn new(max_size: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            current_size: 0,
            max_size,
            protocol_max_size: max_size,
        }
    }

    #[inline]
    fn entry_size(name: &[u8], value: &[u8]) -> usize {
        name.len()
            .saturating_add(value.len())
            .saturating_add(DYNAMIC_ENTRY_OVERHEAD)
    }

    fn set_protocol_max_size(&mut self, new_limit: usize) {
        self.protocol_max_size = new_limit;
        if self.max_size > new_limit {
            self.set_max_size(new_limit);
        }
    }

    fn set_max_size(&mut self, new_max: usize) {
        self.max_size = new_max;
        self.evict_to_fit(0);
    }

    fn evict_to_fit(&mut self, extra_needed: usize) {
        while self.current_size.saturating_add(extra_needed) > self.max_size {
            let Some(evicted) = self.entries.pop_back() else {
                break;
            };
            self.current_size = self.current_size.saturating_sub(evicted.entry_size());
        }
    }

    fn insert(&mut self, name: &[u8], value: &[u8]) {
        let sz = Self::entry_size(name, value);
        // RFC 7541 §4.4：若新条目自身大于当前表上限，清空整个动态表并不插入
        if sz > self.max_size {
            self.entries.clear();
            self.current_size = 0;
            return;
        }
        self.evict_to_fit(sz);
        self.entries.push_front(DynamicEntry::new(name, value));
        self.current_size += sz;
    }

    fn get(&self, index_1_based: usize) -> Result<(&[u8], &[u8]), H2Error> {
        if index_1_based == 0 {
            return Err(H2Error::Compression("HPACK 索引不能为 0"));
        }
        if index_1_based <= STATIC_TABLE.len() {
            Ok(STATIC_TABLE[index_1_based - 1])
        } else {
            let dyn_idx = index_1_based - STATIC_TABLE.len() - 1;
            self.entries
                .get(dyn_idx)
                .map(|entry| (entry.name(), entry.value()))
                .ok_or(H2Error::Compression("HPACK 动态表索引越界"))
        }
    }

    fn find(&self, name: &[u8], value: &[u8]) -> (Option<usize>, Option<usize>) {
        let mut name_match: Option<usize> = None;

        for (i, &(sn, sv)) in STATIC_TABLE.iter().enumerate() {
            if sn == name {
                if sv == value {
                    return (Some(i + 1), Some(i + 1));
                }
                if name_match.is_none() {
                    name_match = Some(i + 1);
                }
            }
        }

        for (i, entry) in self.entries.iter().enumerate() {
            if entry.name() == name {
                let idx = STATIC_TABLE.len() + 1 + i;
                if entry.value() == value {
                    return (Some(idx), Some(idx));
                }
                if name_match.is_none() {
                    name_match = Some(idx);
                }
            }
        }

        (None, name_match)
    }
}

/// 编码 RFC 7541 §5.1 变长前缀整数。
pub(crate) fn encode_int(mut value: usize, prefix_bits: u8, first_mask: u8, dst: &mut Vec<u8>) {
    let max_prefix = (1usize << prefix_bits) - 1;
    if value < max_prefix {
        dst.push(first_mask | (value as u8));
        return;
    }
    dst.push(first_mask | (max_prefix as u8));
    value -= max_prefix;
    while value >= 128 {
        dst.push(((value & 0x7f) as u8) | 0x80);
        value >>= 7;
    }
    dst.push(value as u8);
}

/// 解码 RFC 7541 §5.1 变长前缀整数（含防溢出校验）。
pub(crate) fn decode_int(src: &[u8], pos: &mut usize, prefix_bits: u8) -> Result<usize, H2Error> {
    if *pos >= src.len() {
        return Err(H2Error::Compression("HPACK 整数意外截断"));
    }
    let max_prefix = (1usize << prefix_bits) - 1;
    let first = (src[*pos] as usize) & max_prefix;
    *pos += 1;
    if first < max_prefix {
        return Ok(first);
    }

    let mut value = max_prefix;
    let mut shift: u32 = 0;
    loop {
        if *pos >= src.len() {
            return Err(H2Error::Compression("HPACK 变长整数缺少终止字节"));
        }
        let b = src[*pos];
        *pos += 1;
        let part = (b & 0x7f) as usize;
        if shift >= usize::BITS || (shift > 0 && (part >> (usize::BITS - shift)) != 0) {
            return Err(H2Error::Compression("HPACK 整数左移溢出"));
        }
        let add = part << shift;
        value = value
            .checked_add(add)
            .ok_or(H2Error::Compression("HPACK 整数累加溢出"))?;
        if (b & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn encode_string(data: &[u8], dst: &mut Vec<u8>) {
    let huff_len = huffman_encoded_len(data);
    if huff_len < data.len() {
        encode_int(huff_len, 7, 0x80, dst);
        huffman_encode(data, dst);
    } else {
        encode_int(data.len(), 7, 0x00, dst);
        dst.extend_from_slice(data);
    }
}

/// 解码 HPACK 字符串并返回借用切片：非 Huffman 字符串零拷贝直接切片返回，
/// Huffman 字符串解码至可复用的 `scratch` 缓冲区以消除每次分配。
fn decode_string_ref<'a>(
    src: &'a [u8],
    pos: &mut usize,
    scratch: &'a mut Vec<u8>,
) -> Result<&'a [u8], H2Error> {
    if *pos >= src.len() {
        return Err(H2Error::Compression("HPACK 字符串缺少长度字节"));
    }
    let is_huffman = (src[*pos] & 0x80) != 0;
    let len = decode_int(src, pos, 7)?;
    if src.len().saturating_sub(*pos) < len {
        return Err(H2Error::Compression("HPACK 字符串负载长度越界"));
    }
    let slice = &src[*pos..*pos + len];
    *pos += len;
    if is_huffman {
        scratch.clear();
        huffman_decode_into(slice, scratch)?;
        Ok(scratch.as_slice())
    } else {
        Ok(slice)
    }
}

/// 判断头部是否为敏感凭据（RFC 7541 §7.1.3 要求使用 Never Indexed `0x10` 防止 CRIME/压缩侧信道）。
#[inline]
fn is_sensitive_header(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"authorization")
        || name.eq_ignore_ascii_case(b"proxy-authorization")
        || name.eq_ignore_ascii_case(b"cookie")
}

/// HPACK 编码器（负责将请求头列表编码为 Header Block Fragment）。
#[derive(Debug, Clone)]
pub struct HpackEncoder {
    table: DynamicTable,
    pending_size_update: Option<(usize, usize)>,
}

impl Default for HpackEncoder {
    fn default() -> Self {
        Self::new(DEFAULT_HEADER_TABLE_SIZE)
    }
}

impl HpackEncoder {
    /// 创建指定动态表容量上限的 HPACK 编码器。
    pub fn new(max_table_size: usize) -> Self {
        Self {
            table: DynamicTable::new(max_table_size),
            pending_size_update: None,
        }
    }

    /// 响应对端 `SETTINGS_HEADER_TABLE_SIZE` 更新编码端动态表上限。
    pub fn update_max_table_size(&mut self, new_max: usize) {
        let clamped = new_max.min(DEFAULT_HEADER_TABLE_SIZE);
        self.table.set_protocol_max_size(clamped);
        self.table.set_max_size(clamped);
        self.pending_size_update = match self.pending_size_update {
            Some((min_seen, _)) => Some((min_seen.min(clamped), clamped)),
            None => Some((clamped, clamped)),
        };
    }

    /// 将一组 `(name, value)` 编码为 HPACK 字节流并追加到 `dst`。
    pub fn encode<'a, I>(&mut self, headers: I, dst: &mut Vec<u8>)
    where
        I: IntoIterator<Item = (&'a [u8], &'a [u8])>,
    {
        // RFC 7541 §4.2：若表上限发生变更，必须在下一个头部块起始处发出动态表大小更新指令
        if let Some((min_sz, final_sz)) = self.pending_size_update.take() {
            if min_sz < final_sz {
                encode_int(min_sz, 5, 0x20, dst);
            }
            encode_int(final_sz, 5, 0x20, dst);
        }

        for (name, value) in headers {
            if is_sensitive_header(name) {
                // 敏感头禁止进入动态表，采用 Literal Never Indexed (0x10)
                let (_, name_idx) = self.table.find(name, value);
                if let Some(idx) = name_idx {
                    encode_int(idx, 4, 0x10, dst);
                } else {
                    dst.push(0x10);
                    encode_string(name, dst);
                }
                encode_string(value, dst);
                continue;
            }

            let (exact_idx, name_idx) = self.table.find(name, value);
            if let Some(idx) = exact_idx {
                // Indexed Header Field (0x80)
                encode_int(idx, 7, 0x80, dst);
                continue;
            }

            // 对于频繁变化或高熵的 Range 头不入动态表，其余常用头启用增量索引复用
            let should_index = !name.eq_ignore_ascii_case(b"range")
                && !name.eq_ignore_ascii_case(b"if-range")
                && DynamicTable::entry_size(name, value) <= self.table.max_size;

            if should_index {
                if let Some(idx) = name_idx {
                    encode_int(idx, 6, 0x40, dst);
                } else {
                    dst.push(0x40);
                    encode_string(name, dst);
                }
                encode_string(value, dst);
                self.table.insert(name, value);
            } else {
                // Literal Header Field without Indexing (0x00)
                if let Some(idx) = name_idx {
                    encode_int(idx, 4, 0x00, dst);
                } else {
                    dst.push(0x00);
                    encode_string(name, dst);
                }
                encode_string(value, dst);
            }
        }
    }
}

/// 单个已解码的 HPACK 头部键值对 `(name, value)`。
pub type HeaderField = (Vec<u8>, Vec<u8>);

/// HPACK 解码器（维护对端到本端的动态表状态，并复用解码临时缓冲消除高频小分配）。
#[derive(Debug, Clone)]
pub struct HpackDecoder {
    table: DynamicTable,
    max_header_list_size: usize,
    name_scratch: Vec<u8>,
    value_scratch: Vec<u8>,
}

impl Default for HpackDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_HEADER_TABLE_SIZE, DEFAULT_MAX_HEADER_LIST_SIZE)
    }
}

impl HpackDecoder {
    /// 创建指定动态表上限与头部列表字节上限的 HPACK 解码器。
    pub fn new(protocol_max_table_size: usize, max_header_list_size: usize) -> Self {
        Self {
            table: DynamicTable::new(protocol_max_table_size),
            max_header_list_size,
            name_scratch: Vec::new(),
            value_scratch: Vec::new(),
        }
    }

    /// 调整本端向对端通告的 `SETTINGS_HEADER_TABLE_SIZE`。
    pub fn set_protocol_max_table_size(&mut self, new_limit: usize) {
        self.table.set_protocol_max_size(new_limit);
    }

    /// 流式解码完整的 HPACK 头部块，通过回调 `on_header(name, value)` 零拷贝交付每条头部字段。
    ///
    /// - 静态表/动态表命中与未压缩字面量直接借用零拷贝切片；
    /// - Huffman 字符串复用内部 `scratch` 缓冲区解码；
    /// - 仅在增量索引写入动态表时执行单次精确容量分配，避免中间 `Vec` 与重复 `clone()`。
    pub fn decode_with<F>(&mut self, src: &[u8], mut on_header: F) -> Result<(), H2Error>
    where
        F: FnMut(&[u8], &[u8]) -> Result<(), H2Error>,
    {
        let mut pos = 0usize;
        let mut total_list_bytes = 0usize;
        let mut seen_header = false;
        let max_list_size = self.max_header_list_size;

        while pos < src.len() {
            let b = src[pos];
            if (b & 0x80) != 0 {
                // 1. Indexed Header Field (RFC 7541 §6.1)
                seen_header = true;
                let idx = decode_int(src, &mut pos, 7)?;
                let (name, value) = self.table.get(idx)?;
                Self::account_header_size(max_list_size, &mut total_list_bytes, name, value)?;
                on_header(name, value)?;
            } else if (b & 0xC0) == 0x40 {
                // 2. Literal Header Field with Incremental Indexing (RFC 7541 §6.2.1)
                seen_header = true;
                let idx = decode_int(src, &mut pos, 6)?;
                let name: &[u8] = if idx == 0 {
                    decode_string_ref(src, &mut pos, &mut self.name_scratch)?
                } else if idx <= STATIC_TABLE.len() {
                    // 静态表项为 `'static` 借用，不与 `self.table.insert` 冲突，零拷贝
                    STATIC_TABLE[idx - 1].0
                } else {
                    self.name_scratch.clear();
                    self.name_scratch.extend_from_slice(self.table.get(idx)?.0);
                    self.name_scratch.as_slice()
                };
                let value = decode_string_ref(src, &mut pos, &mut self.value_scratch)?;
                Self::account_header_size(max_list_size, &mut total_list_bytes, name, value)?;
                self.table.insert(name, value);
                on_header(name, value)?;
            } else if (b & 0xE0) == 0x20 {
                // 3. Dynamic Table Size Update (RFC 7541 §6.3)
                if seen_header {
                    return Err(H2Error::Compression(
                        "HPACK 动态表大小更新指令只能出现在头部块起始位置",
                    ));
                }
                let new_size = decode_int(src, &mut pos, 5)?;
                if new_size > self.table.protocol_max_size {
                    return Err(H2Error::Compression(
                        "HPACK 动态表大小更新超过 SETTINGS_HEADER_TABLE_SIZE 上限",
                    ));
                }
                self.table.set_max_size(new_size);
            } else {
                // 4. Literal without Indexing (0x00) 或 Never Indexed (0x10) (RFC 7541 §6.2.2 / §6.2.3)
                seen_header = true;
                let idx = decode_int(src, &mut pos, 4)?;
                let name: &[u8] = if idx == 0 {
                    decode_string_ref(src, &mut pos, &mut self.name_scratch)?
                } else {
                    self.table.get(idx)?.0
                };
                let value = decode_string_ref(src, &mut pos, &mut self.value_scratch)?;
                Self::account_header_size(max_list_size, &mut total_list_bytes, name, value)?;
                on_header(name, value)?;
            }
        }

        if self.name_scratch.capacity() > SCRATCH_SHRINK_THRESHOLD {
            self.name_scratch.clear();
            self.name_scratch.shrink_to(SCRATCH_RETAIN_CAP);
        }
        if self.value_scratch.capacity() > SCRATCH_SHRINK_THRESHOLD {
            self.value_scratch.clear();
            self.value_scratch.shrink_to(SCRATCH_RETAIN_CAP);
        }

        Ok(())
    }

    /// 解码完整的 HPACK 头部块，返回顺序保留的 `(name, value)` 列表（支持重复头名如 `set-cookie`）。
    pub fn decode(&mut self, src: &[u8]) -> Result<Vec<HeaderField>, H2Error> {
        let mut out = Vec::with_capacity(16);
        self.decode_with(src, |name, value| {
            out.push((name.to_vec(), value.to_vec()));
            Ok(())
        })?;
        Ok(out)
    }

    #[inline]
    fn account_header_size(
        max_header_list_size: usize,
        total: &mut usize,
        name: &[u8],
        value: &[u8],
    ) -> Result<(), H2Error> {
        let entry = DynamicTable::entry_size(name, value);
        *total = total.saturating_add(entry);
        if *total > max_header_list_size {
            return Err(H2Error::Compression("HPACK 解码头部总长度超过最大限制"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hpack_rfc7541_request_sequence_and_dynamic_table_eviction() {
        let mut enc = HpackEncoder::new(256);
        let mut dec = HpackDecoder::new(256, DEFAULT_MAX_HEADER_LIST_SIZE);

        let req1: Vec<(&[u8], &[u8])> = vec![
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":path", b"/files/archive.bin"),
            (b":authority", b"cdn.example.com"),
            (b"user-agent", b"dtool/0.1.0"),
            (b"authorization", b"Bearer secret-token"),
            (b"range", b"bytes=0-65535"),
        ];
        let mut block1 = Vec::new();
        enc.encode(req1.iter().copied(), &mut block1);
        let decoded1 = dec.decode(&block1).unwrap();
        let expected1: Vec<(Vec<u8>, Vec<u8>)> = req1
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();
        assert_eq!(decoded1, expected1);

        // 第二次请求应复用动态表中的 :authority / user-agent / :path，体积显著缩小
        let req2: Vec<(&[u8], &[u8])> = vec![
            (b":method", b"GET"),
            (b":scheme", b"https"),
            (b":path", b"/files/archive.bin"),
            (b":authority", b"cdn.example.com"),
            (b"user-agent", b"dtool/0.1.0"),
            (b"range", b"bytes=65536-131071"),
        ];
        let mut block2 = Vec::new();
        enc.encode(req2.iter().copied(), &mut block2);
        assert!(block2.len() < block1.len());
        let decoded2 = dec.decode(&block2).unwrap();
        let expected2: Vec<(Vec<u8>, Vec<u8>)> = req2
            .iter()
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect();
        assert_eq!(decoded2, expected2);

        // 动态表缩容同步更新
        enc.update_max_table_size(64);
        let mut block3 = Vec::new();
        enc.encode([(b":status".as_slice(), b"206".as_slice())], &mut block3);
        let decoded3 = dec.decode(&block3).unwrap();
        assert_eq!(decoded3, vec![(b":status".to_vec(), b"206".to_vec())]);
    }

    #[test]
    fn hpack_rejects_mid_block_size_update_and_oversized_update() {
        let mut dec = HpackDecoder::new(256, DEFAULT_MAX_HEADER_LIST_SIZE);
        // 头部字段 (0x82 = :method GET) 之后紧跟 Dynamic Table Size Update (0x20) 必须拒绝
        assert!(dec.decode(&[0x82, 0x20]).is_err());
        // Dynamic Table Size Update 超过 protocol_max_size (256) 必须拒绝
        let mut bad = Vec::new();
        encode_int(512, 5, 0x20, &mut bad);
        assert!(dec.decode(&bad).is_err());
        // 索引 0 必须拒绝
        assert!(dec.decode(&[0x80]).is_err());

        // 64 位下在 shift=63 处高位溢出（编码值 2^64 + 127）必须报错而非静默回绕为 0
        let mut pos = 0;
        let overflow_varint = [0x7f, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        assert!(decode_int(&overflow_varint, &mut pos, 7).is_err());
    }

    #[test]
    fn hpack_decode_with_reuses_scratch_and_handles_dynamic_name_ref() {
        let mut enc = HpackEncoder::new(1024);
        let mut dec = HpackDecoder::new(1024, DEFAULT_MAX_HEADER_LIST_SIZE);

        // 先插入自定义头名进入动态表，再用相同头名 + 不同头值触发动态表名引用增量索引
        let mut block1 = Vec::new();
        enc.encode(
            [
                (b":status".as_slice(), b"200".as_slice()),
                (b"x-custom-download-id".as_slice(), b"alpha-0001".as_slice()),
                (b"etag".as_slice(), b"\"v1-abcdef\"".as_slice()),
            ],
            &mut block1,
        );
        let mut collected1 = Vec::new();
        dec.decode_with(&block1, |k, v| {
            collected1.push((k.to_vec(), v.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(collected1.len(), 3);
        assert_eq!(collected1[1], (b"x-custom-download-id".to_vec(), b"alpha-0001".to_vec()));

        let mut block2 = Vec::new();
        enc.encode(
            [
                (b":status".as_slice(), b"206".as_slice()),
                (b"x-custom-download-id".as_slice(), b"beta-0002".as_slice()),
                (b"etag".as_slice(), b"\"v1-abcdef\"".as_slice()),
            ],
            &mut block2,
        );
        let mut collected2 = Vec::new();
        dec.decode_with(&block2, |k, v| {
            collected2.push((k.to_vec(), v.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            collected2,
            vec![
                (b":status".to_vec(), b"206".to_vec()),
                (b"x-custom-download-id".to_vec(), b"beta-0002".to_vec()),
                (b"etag".to_vec(), b"\"v1-abcdef\"".to_vec()),
            ]
        );
    }
}
