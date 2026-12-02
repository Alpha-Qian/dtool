use http::Uri;
use std::io::Write;

pub trait CookieJar {
    type Error;

    /// 处理响应中的一个 Set-Cookie 头。`url` 是产生该响应的请求 URL。
    fn set_cookie(&mut self, url: &Uri, field: &[u8]) -> Result<(), Self::Error>;

    /// 把适用于 `url` 的 cookie 以 `name=value; name2=value2` 的形式写入 `out`。
    fn get_cookie(&self, url: &Uri, request: &mut impl Write) -> std::io::Result<usize>;
}

struct NoopCookie;

impl CookieJar for NoopCookie {
    type Error = !;
    fn set_cookie(&mut self, url: &Uri, field: &[u8]) -> Result<(), Self::Error> {
        Ok(())
    }
    fn get_cookie(&self, url: &Uri, out: &mut impl Write) -> std::io::Result<usize> {
        Ok(0)
    }
}
