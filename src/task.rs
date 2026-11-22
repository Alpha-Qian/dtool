//! 试试将Uri和File放在一起会怎么样，但好像不太好

use compio::fs::File;
use http::Uri;
use slab::Slab;

type TaskSlab = Slab<Task>;

type TaskId = usize;

struct Task {
    url: Uri,
    file: File,
}






