use std::io::Write;
use compio::{
    buf::BufResult, io::{AsyncRead, AsyncReadExt, AsyncWriteExt}, net::TcpStream,
};


#[compio::main]
async fn main() -> std::io::Result<()> {
    let mut stream = TcpStream::connect("example.com:80").await?;

    // 1. 构造请求：Vec<u8> 实现了 io::Write
    let mut req = Vec::with_capacity(512);
    write!(req, "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: keep-alive\r\n\r\n")?;

    // 2. 发送：所有权移交，完成后原样还回
    let BufResult(res, mut req) = stream.write_all(req).await;
    res?;
    req.clear(); // 还回来的 buffer 可以清空后复用，下个请求不用重新分配

    // 3. 读取响应并用 httparse 解析
    let mut buf = Vec::with_capacity(8192);
    loop {
        if buf.capacity() - buf.len() < 1024 {
            buf.reserve(4096); // read 写入的是 Vec 的剩余容量
        }
        let BufResult(res, b) = stream.read(buf).await;
        buf = b;
        if res? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }

        // headers 数组借用 buf，所以每轮重新创建
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut resp = httparse::Response::new(&mut headers);
        match resp.parse(&buf) {
            Ok(httparse::Status::Complete(head_len)) => {
                println!("status = {:?}, 头部 {} 字节", resp.code, head_len);
                // body 从 buf[head_len..] 开始，按 Content-Length 或 chunked 继续读
                break;
            }
            Ok(httparse::Status::Partial) => continue,
            Err(e) => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        }
    }
    Ok(())
}
