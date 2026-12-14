use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test]
async fn rrc_n1_expired_ready_socket_cannot_write_handshake_bytes() {
    let (stream, mut observer) = UnixStream::pair().unwrap();
    stream.writable().await.unwrap();
    let deadline = RexAdapter::deadline();
    let mut socket = Socket {
        stream,
        deadline,
        paste_effect: None,
        read_wake: None,
    };
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    let write = socket.write(b"GET /api/control HTTP/1.1\r\n\r\n").await;
    drop(socket);
    tokio::time::resume();
    let mut bytes = Vec::new();
    observer.read_to_end(&mut bytes).await.unwrap();
    assert!(
        bytes.is_empty(),
        "expired socket emitted handshake bytes: {bytes:?}"
    );
    assert_eq!(write.unwrap_err().kind(), io::ErrorKind::TimedOut);
}
