use compio::fs::File;



struct RcFile{
    pub(crate) count: usize,
    pub(crate) file_fd: File,
}

