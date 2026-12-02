//!里面装每一个实际运行的写入缓冲区条目
//!
//!

use std::{cell::UnsafeCell, collections::VecDeque, mem::swap, task::{Poll::{Pending, Ready}, Waker}};

use slab::Slab;

use crate::mem_pool::Mem;
type FileIndex = usize;

//writer在空闲时会遍历每一个待写入的条目并写入
type HandleSlab = Slab<WriteHandle>;

type HandlerIndex = usize;

///单个待写入句柄
pub struct WriteHandle{

    // TaskSlab中的索引
    pub(crate) task_index: usize,


    //在文件中的写入位置
    pub(crate) position: i64,
    pub(crate) total_len: usize,

    //可直接用向量化写入的字段
    pub(crate) vector_iobuf: Vec<Vec<u8>>,

    // WARNING: 弃用，改为写入者关闭时自行刷新
    // true: 网络字节流写入者已被关闭，刷新完缓冲区即可关闭
    // pub(crate) writer_closed: bool,
}



/// 地址稳定的集中写入管理器，便于下载协程和写入协程同时访问
/// TODO: 考虑改名为CentorBuffer
pub struct HandleClient {
    pub(crate)  handlers: HandleSlab,
    pub(crate) total_len: usize,
}

/// 和下载管理器通信的句柄
pub struct WriteChannel {

    /// 建议单个句柄的缓冲大小超过时加入写入清单，边缘触发
    pub(crate) suggest_flush_size: usize,

    /// 响应需要立即写入的句柄
    pub(crate) flush_quene: Vec<HandlerIndex>,

    /// Some代表写入器处于休眠状态
    pub(crate) writer_waker: Option<Waker>
    // pub(crate) command: ExecuteCommand,
}

/// 
pub enum ExecuteCommand {
    FlushEnough,
    FlushAll,
}


impl HandleClient {
    pub fn new() -> Self {
        Self {
            handlers: Slab::new(),
            total_len: 0,
        }
    }

    pub fn new_handle(&mut self, file_index: FileIndex) -> HandlerIndex {
        let val = WriteHandle {
            file_index,
            vector_iobuf: Vec::new(),
        };
        self.handlers.insert(val)
    }


    pub fn push_buffer(&mut self, buffer_index: HandlerIndex, buffer: Vec<u8>) {
        self.total_len += buffer.len();
        self.handlers[buffer_index].vector_iobuf.push(buffer);
    }

    pub fn take_vec_iobuf(&mut self, buffer_index: HandlerIndex) -> Vec<Vec<u8>> {
        let empty = Vec::new();
        let t = &mut self.handlers[buffer_index].vector_iobuf;
        self.total_len -= t.len();
        swap(t, &mut empty);
        return empty
    }

    // TODO: 还没想好移除怎么处理
    // fn remove_handler(&mut self, index: HandlerIndex) ->

}

impl WriteChannel {
    pub fn new() -> Self {
        Self { 
            suggest_flush_size: 1024 ** 2, 
            flush_quene: Vec::new(),
        }
    }

    /// safety:
    ///   
    /// 由写入执行者调用，等待字段中的waker唤醒
    pub async unsafe  fn wait_on_channel(this: &UnsafeCell<Self>) {
        let yielded = false;

        std::future::poll_fn(|cx| {
            if !yielded {
                let waker = cx.waker().clone();
                this.as_mut_unchecked().writer_waker = Some(waker);
                yielded = true;
                return Pending
            }
            return Ready(())
        }).await
    }

    /// 如歌写入执行器在休眠，则唤醒
    pub fn wake_write_executer(&mut self) {
        if let Some(waker) = self.writer_waker.take() {
            waker.wake();
        }
    }

    pub pub fn take_wirte_quene(&mut self, mem: Mem) -> Vec<HandlerIndex> {
        // TODO: 交换MEM和Vec
    }


}

impl WriteHandle {
    pub(crate) fn new(position: i64, task_index: usize) -> Self {
        Self {
            task_index,
            vector_iobuf: Vec::new(),
            position,
            total_len: 0,
        }
    }

    pub(crate) fn push_buffer(&mut self, buf: Vec<u8>) {
        self.total_len += buf.len();
        self.vector_iobuf.push(buf);
    }

    pub(crate) fn write_advance(&mut self) -> Vec<Vec<u8>> {
        self.position += self.total_len as i64;
        self.total_len = 0;
        let t = Vec::new();
        swap(&mut self.vector_iobuf, &mut t);
        return t
    }

}


