//! 决定向服务器发送哪些请求头，如何嗅探
//! http应用层级
//!
//! 应用层如何处理各个数据:
//!   永久记住:
//!     raw_url,
//!     cookie,
//!     etag,
//!     last_motifield,
//!     custom_headers,
//!   只单次下载内记住，任何形式暂停任务都会清除:
//!     连接类型(可续传/ 不可续传 / 单连接嗅探中, 不可续传下载不能暂停是上层要做的工作)
//!   每个连接都要验证:
//!     响应码是否正确
//!     Etag，LastMotifield对不对
//!     返回的Range是否正常
//!

use compio::io::AsyncWriteExt;
use http::Uri;
use httparse::Header;


// Self: 记录下载运行时需要保存的信息
pub trait HeaderStrategy {
    // 每次暂停，持久化，Self会被转换成Self::Data
    // Self::Data会在任务创建时创建，再被转换为Self
    type Packed;

    type Error;

    // 第一个连接肯定是从持久化状态恢复
    fn build_full_header(parked: &Self::Packed) -> (Uri, impl Iterator<Item = Header<'_>>);

    // 用Self::Data检查响应正确性，才算正式“握手”开始下载并转换为Self
    fn from_full_response_header(
        data: Self::Packed,
        final_url: Uri,
        status: u16,
        headers: impl IntoIterator<Item = Header<'_>>,
    ) -> Result<Self, Self::Error>
    where
        Self: Sized;

    // 多连接或恢复，此时已没有Self::Data
    fn build_part_header(&self, start: u64, end: u64) -> (Uri, impl Iterator<Item = Header<'_>>);

    // 检查部分响应响应头
    fn check_part_header(
        &self,
        except_start: u64,
        except_end: u64,
        headers: impl Iterator<Item = Header<'_>>,
    ) -> Result<(), Self::Error>;

    // 若需要借用 self 请改为: fn as_data(&self) -> Self::Data<'_>;
    //
    // 实现应该符合Let it crash思想，尽可能抹除状态
    fn into_data(self) -> Self::Packed
    where
        Self: Sized;
}
struct HttpCheck {
    raw_url: Uri,
    fina_url: Uri,
}

struct HttpPark<'a, const N: usize> {
    url: Uri,
    headers: [Header<'a>; N],
}

struct TopError;

impl HeaderStrategy for HttpCheck {
    type Packed = Uri;

    type Error = TopError;

    fn build_full_header(packed: &Self::Packed) -> (Uri, impl Iterator<Item = Header<'_>>) {
        todo!()
    }

    fn from_full_response_header(
        data: Self::Packed,
        fina_url: Uri,
        status: u16,
        headers: impl IntoIterator<Item = Header<'_>>,
    ) -> Result<Self, Self::Error>
    where
        Self: Sized,
    {
        Self {
            raw_url: data,
            fina_url,
        }
        .into()
    }

    fn build_part_header(&self) -> impl Iterator<Item = Header<'_>> {
        todo!()
    }

    fn check_part_header(
        &self,
        except_start: u64,
        except_end: u64,
        headers: impl Iterator<Item = Header<'_>>,
    ) -> Result<(), Self::Error> {
        headers
    }

    fn into_data(self) -> Self::Packed
    where
        Self: Sized,
    {
        self.raw_url
    }
}

fn is_range_of(start: u64, end: u64) -> impl for<'a, 'b> FnOnce(&'a Header<'b>) -> Result<(), ()> {
    move |header| Ok(())
}

// =============================================================

/// 对应永久记住的内容
struct TaskData {
    raw_url: Uri,
}

fn build_frist_request<St>(response: Vec<u8>, custom_headers: ()) -> Vec<u8> {
    todo!()
}

// ===================  Header检查适配器 =====================

fn start_check<T>(t: T) -> Result<T, !> {
    Ok(t)
}

enum HeaderError {
    NoExist(&'static str),
}

// 1. CheckExt 接收两个泛型参数 <T, E>，而不是关联类型 Item = ...
pub trait HeaderIter<'a>: CheckExt<Header<'a>, HeaderError> {
    fn exist_and_check(
        self,
        name: &'static str,
        f: impl FnMut(&[u8]) -> Result<(), HeaderError>,
    ) -> impl Iterator<Item = Result<Header<'a>, HeaderError>> {
        self.exist_header_name(name).check_header_value(name, f)
    }

    fn check_header_value(
        self,
        name: &'static str,
        // 2. f 需要 mut 才能在闭包中作为 FnMut 调用
        mut f: impl FnMut(&[u8]) -> Result<(), HeaderError>,
    ) -> impl Iterator<Item = Result<Header<'a>, HeaderError>> {
        // 3. 闭包需要 move 捕获 name 和 f，且 if 需要补全 else 分支返回 Ok(())
        self.check(move |x| if x.name == name { f(x.value) } else { Ok(()) })
    }

    fn exist_header_name(
        self,
        name: &'static str,
    ) -> impl Iterator<Item = Result<Header<'a>, HeaderError>> {
        // 4. 两个闭包都需要 move 捕获 name，避免借用局部变量 name 导致生命周期报错
        self.exist(move |x| x.name == name, move || HeaderError::NoExist(name))
    }
}

// 5. 需要为符合条件的迭代器实现 HeaderIter，否则链式调用 .check_header_value() 会找不到方法
impl<'a, I> HeaderIter<'a> for I where I: Iterator<Item = Result<Header<'a>, HeaderError>> {}
trait CheckExt<T, E>: Iterator<Item = Result<T, E>> + Sized {
    #[inline]
    fn check<F>(self, mut f: F) -> impl Iterator<Item = Result<T, E>>
    where
        F: for<'a> FnMut(&'a T) -> Result<(), E>,
    {
        self.map(move |res| res.and_then(|item| f(&item).map(|()| item)))
    }

    //至少包含...（让pred返回true)否则返回错误
    #[inline]
    fn exist<F>(
        self,
        mut pred: F,
        on_not_contain: impl FnOnce() -> E,
    ) -> impl Iterator<Item = Result<T, E>>
    where
        F: for<'a> FnMut(&'a T) -> bool,
    {
        let mut contained = false;
        let mut done = false;
        std::iter::from_fn(move || {
            if done {
                return None;
            }
            match self.next() {
                Some(Ok(t)) => {
                    contained = contained || pred(&t);
                    return Some(Ok(t));
                }
                e @ Some(Err(_)) => return e,
                None => {
                    done = true;
                    if !contained {
                        return Some(Err(on_not_contain()));
                    };
                    return None;
                }
            }
        })
    }

    fn run(mut self) -> Result<(), E> {
        self.try_for_each(|res| res.map(drop))
    }
}

impl<I, T, E> CheckExt<T, E> for I where I: Iterator<Item = Result<T, E>> {}

// ===================宏
//

// let iter = headers![
//     "Content-Type" => "application/json",
//     "Authorization" => "Bearer xxx",
//     "User-Agent" => "MyRustApp",
// ];
macro_rules! headers {
    ($( $name:expr => $value:expr ),* $(,)?) => {
        [
            $(
                Header {
                    name: $name,
                    value: $value.as_bytes(),
                },
            )*
        ].into_iter()
    };
}
