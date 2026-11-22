use compio::fs::File;

use crate::write_client::WriteClient;


async fn handle_once(write_client: &mut WriteClient) {
    let mut client = write_client;
    let Some(request) = client.take_write_request() else {
        return 
    };

    let file = client.get_file_mut(request.file_index).unwrap();
    file.
}
