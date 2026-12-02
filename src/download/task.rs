//! 试试将Uri和File放在一起会怎么样，但好像不太好

use std::{cell::UnsafeCell, error::Error, num::{NonZero, NonZeroU64}};

use clap::builder::Str;
use compio::fs::File;
use http::Uri;
use slab::Slab;

pub struct Task {
    // 原始url
    raw_url: Uri,
    // 最终url，TODO: 应该改为最后一个永久重定向的URL吗？
    final_url: Uri,

    etag: Option<String>,
    // last_motifield: Option<String>,

    file_size: Option<u64>,

    // TODO: 弃用FileSlab，由F, etagileIndex索引改为TaskIndex索引
    pub(crate) file: File,
    //从网络下载的总数据大小
    download_len: u64,
    //下载类型及连接数
    connect_info: ConnectType,
}

impl Task {
    async fn new(file: File, url: Uri) -> Result<Self, impl Error> {
        // TODO: 创建首个访问并获取文件类型, final_url, etag, 进入嗅探模式

        let file_size: u64 = todo!();

        let handle_state = HandleState::Downloading(NonZero::new(file_size).unwrap());

        let connect_info = ConnectType::Sniffing { singe_clonnect_remain:handle_state};

        Self {
            raw_url: url,
            final_url: url,
            etag: None,
            file_size,
            file,
            download_len: 0,
            connect_info: todo!(),
        };
    }

    fn to_muti_connect(&mut self) -> (&mut ()){
        let ConnectType::Sniffing { singe_clonnect_remain } =self.connect_info else { panic!()};

        let connects = Slab::new();
        connects.insert(val);

        self.connect_info = ConnectType::MutiConnect{
            connects, 
            idle_slice: Vec::new(),
        };
        // TODO:返回MutiConnect后的两个字段
        todo!()
    }

    pub fn to_singe_connect(&mut self) -> &mut HandleState<NonZero<u64>> {
        let ConnectType::Sniffing { singe_clonnect_remain } =self.connect_info else { panic!()};
        self.connect_info = ConnectType::SingeConnect { slice_info: singe_clonnect_remain }
        // TODO: 返回singeconnect中的字段
        todo!()
    }




    /// 对于sniffing和 singe_connect来说，task_index可以是任意值
    /// 由WriterExecuter在关闭WriteHandle时调用
    #[must_use("CLosed returned File!")]
    fn on_hander_drop(&mut self, task_index: usize) {
        match self.connect_info {
            ConnectType::Sniffing{
                singe_clonnect_remain 
            } => 
        }
    }

    fn task_state(&self) -> TaskState {
        match self.connect_info {
            ConnectType::Sniffing => TaskState::Sniffing,
            ConnectType::MutiConnect => TaskState::MutiConnect,
            ConnectType::SingeConnect => TaskState::SIngleConnect,
        }
    }

}

pub enum TaskState {
    Sniffing,
    MutiConnect,
    SIngleConnect,
}
