//! 单个连接处理流程：
//!   生成请求报文(全请求或部分请求)
//!   发送
//!   接收响应报文
//!   检查响应头 (全请求或部分请求)
//!   拷贝响应体到4K对齐地址缓冲区
//!   在新缓冲区和内存池上启动接收-写入循环
//!   
//!

use std::cell::UnsafeCell;
use std::ops::{Index, IndexMut};

use compio::BufResult;
use compio::io::{AsyncReadExt, AsyncWriteAtExt, AsyncWriteExt};
use futures::io;
use http::Uri;

use crate::{handle_client::HandleClient, mem_pool::MemPool, task::TaskClient};

use super::header_strategy::HeaderStrategy;
use super::http_methods::{
    put_header,
    build_request,
    redirect_loop,

};

type Start = u64;
type End = u64;

pub(crate) async fn download<S, St>(
    http_socket: impl AsyncFnMut(Uri) -> St,
    range: Option<(Start, End)>, //如果为欸None，就是full下载
    parked: S::Packed,
    mem_pool: &UnsafeCell<MemPool>,
    task_index: usize,
    tasks: &UnsafeCell<TaskClient>,
    handles: &UnsafeCell<HandleClient>,
    handle_index: usize,
) -> Result<(), ()> 
where
    S: HeaderStrategy,
    St: AsyncReadExt + AsyncWriteExt
{
    let (url, headers)= S::build_full_header(parked);
    let http_stream = http_socket(url.clone()).await;

    let request = unsafe {mem_pool.as_mut_unchecked().new_buffer() };

    // TODO: Redict_loop    

    // TODO: build request
    let a = build_request(&url, extra)

    let BufResult(r, buf) = http_stream.write_all(request).await;

    r?;

    buf.clear();
    let response_with_header = buf;

    
    let body: &[u8] = loop {
        // TODO: recv response util get full header
        let BufResult(r, response ) = http_stream.read(response_with_header).await;
        r?;

        // TODO: check recive full response header
    }


    let body: &[u8] = todo!();
    let body_aligned = unsafe{ mem_pool.as_mut_unchecked() }.new_buffer();
    body_aligned.extend(body.into_iter());

    let next_resp_buffer = response_with_header;
    let part = loop {

        // TODO: recv the bytes and push in vector io buffer
        let part = (body_aligned, next_resp_buffer);

        let BufResult(r, mut part) = http_stream.read_vectored(part).await;
        let readed_length = r?;

        if readed_length == 0 { break part;}

        part = if part.0.len() = part.0.capacity() {
            unsafe{
                let handle = &mut handles.as_mut_unchecked().handlers[handle_index];
                handle.push_buffer(buf);
                let new_buf = mem_pool.as_mut_unchecked().new_buffer();
                (part.1, new_buf)
            }
        };
    }

    // TODO: when download compele or get error, flush the buffer in current corotinue, and release
    // the handle
    unsafe {
        let handle = handles.as_mut_unchecked().handlers.remove(handle_index);
        let task = tasks.as_mut_unchecked().tasks.index_mut(task_index);
        let file = &mut task.file;
        part.0.set_len((pa));
        file.write_vectored_all_at()
    }

    
}


async fn close_task(
    task_client: TaskClient,
    handle_client: HandleClient,
    task_index: usize,
    handle_index: usize,
) -> Result<(), io::Error> {
    let to_write;
    let file;
    let handle;
    unsafe {
        let task = &mut task_client.tasks[task_index];
        file = &mut task.file;
        handle = handle_client.handlers.remove(task_index);
        to_write = handle.vector_iobuf;
    }
    file.write_vectored_all_at(handle., pos)


    
}
