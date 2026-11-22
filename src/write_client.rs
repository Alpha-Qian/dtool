use std::collections::VecDeque;
use std::mem::swap;

use compio::fs::File;
use compio::buf::{IoBuf, IoVectoredBuf};
use compio::io::{AsyncWriteAt, AsyncWriteAtExt};
use slab::Slab;

///文件实例分配区
type FileSlab = Slab<File>;

type FileIndex = usize;


///写入单例
pub struct WriteClient {
    request_quene: VecDeque<VectorWriteRequest>,
    total_buffers_len: usize,
    files: FileSlab,
    idle_probility: f32,
    probility_decl: f32,
}


///单个缓冲写入流
struct VectorWriteRequest{
    //FileSlab中的文件索引git clone https://github.com/lean-dojo/TorchLean.git
    pub file_index: FileIndex,

    //可直接通过Vector写入的缓冲区
    pub vector_buffer: Vec<Vec<u8>>,

    //缓中的数据大小
    total_len: usize,

    //写入位置
    posititon: i64,
}

/// 实现了IoVectorBuf直接传给Compio VectorWrite的写入原语
struct IoVector{
    buffers: Vec<Vec<u8>>,
    len: usize,
}

impl WriteClient {
    pub fn new() -> Self {
        Self {
            request_quene: VecDeque::new(),
            total_buffers_len: 0,
            files: Slab::new(),
            idle_probility: 1.0,
            probility_decl: 0.01,
        }
    }


    pub fn insert_new_file(&mut self, file: File) -> FileIndex {
        self.files.insert(file)
    }

    pub fn get_file(&self, file_index: FileIndex) -> Option<& File> {
        self.files.get(file_index)
    }

    pub fn get_file_mut(&mut self, file_index: FileIndex) -> Option<&mut File> {
        self.files.get_mut(file_index)
    }

    pub fn try_remove_file(&mut self, file_index: FileIndex) -> Option<File> {
        self.files.try_remove(file_index)
    }

    pub fn send_vector_write_request(&mut self, request: VectorWriteRequest) {
        self.total_buffers_len += request.total_len;
        self.request_quene.push_front(request);
    }

    pub fn take_write_request(&mut self) -> Option<VectorWriteRequest> {
        let request = self.request_quene.pop_back()?;
        self.total_buffers_len -= request.total_len;
        Some(request)
    }
    
    pub fn total_buffer_len(&self) -> usize {
        self.total_buffers_len
    }


}


impl VectorWriteRequest {

    pub fn new(file_index: FileIndex, position: i64) -> Self {
        Self {
            file_index,
            posititon,
            vector_buffer: Vec::new(),
            total_len: 0,
        }
    }

    ///向批量写入缓冲区向量中推入缓冲区
    pub fn push_buffer(&mut self, buffer: Vec<u8>) {
        self.total_len += buffer.len();
        self.vector_buffer.push(buffer);
    }

    ///完成写入后推进写入位置
    fn advance(&mut self) {
        self.posititon += self.total_len as i64;
        self.total_len = 0;
    }

    pub fn position(&self) -> i64 {
        self.posititon
    }

    pub  fn total_len(&self) -> usize {
        self.total_len
    }

    async fn write_vector_all_in(self, file: &mut File)  {
        file.write_vectored_all_at(self )
    }

    fn borrow_vector_buffer(&mut self) -> VectorWriteRequest {
        todo!()
    }

    fn unborrow_vector_buffer(&mut self, )

    //////
    ///fn borrow_self(&mut self) -> Self {
    ///    todo!()
    ///}
    ///
    ///fn unborrow_self(&mut self, empty_self: Self) {
    ///    todo!()
    ///}


    fn borrow_buffer_vector(&mut self) -> Vec<Bytes> {
        let t = Vec::with_capacity(0);
        swap(&mut self.vector_buffer, &mut t);
        t
    }

    fn unborrow_buffer_vector(&mut self, empty_vec: Vec<Bytes>) {
        debug_assert!(empty_vec.is_empty() && self.vector_buffer.is_empty());
        self.vector_buffer = empty_vec
    }

}


impl IoVectoredBuf for IoVector {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        self.buffers.iter_slice()
    }

    fn total_len(&self) -> usize {
        self.len
    }
}

impl IoVectoredBuf for VectorWriteRequest {
    fn iter_slice(&self) -> impl Iterator<Item = &[u8]> {
        self.vector_buffer.iter_slice()
    }

    fn total_len(&self) -> usize {
        self.total_len
    }
}

impl<B: IoBuf> WriteClient<B> {
    pub fn submit_quene(&mut self, quene: WriteInfo<B>) {
        self.request_quene.push_front(quene);
    }
}

impl<B: IoBuf> WriteInfo<B> {

    pub fn new(file_index: FileIndex, pos: i64, bytes: B) -> Self{
        Self {
            file_index,
            write_position: pos, 
            buffer: bytes
        }
    }

    pub async fn write_all(self, file_slab: &mut FileSlab) {
        let file = &mut file_slab[self.file_index];
        file.write_vectored_at(b, pos)
        
    }



}


//弃用原因：不支持单文件中多位置的写入
//
// //!单个文件的写入请求记录，
// struct FileWriter<B>{
//     file: File,
//     write_request: VecDeque<WriteRequest<B>>
// }
//
//
// struct WriteRequest<B> {
//     position: i64,
//     data: B
// }


async fn quene_write_in()
