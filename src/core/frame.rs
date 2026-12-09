use std::io::{self, Read, Write};

const MAGIC: [u8; 4] = *b"ZYN4";

#[derive(Debug)]
pub enum FrameError {
    ProtocolMismatch,
    TooLarge { size: usize, limit: usize },
    Io(io::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProtocolMismatch => f.write_str("not a zynk v4 frame"),
            Self::TooLarge { size, limit } => write!(f, "frame size {size} exceeds limit {limit}"),
            Self::Io(error) => write!(f, "frame I/O failed: {error}"),
            Self::Json(error) => write!(f, "frame JSON failed: {error}"),
        }
    }
}

pub fn encode_json(value: &impl serde::Serialize, limit: usize) -> Result<Vec<u8>, FrameError> {
    struct Capped {
        bytes: Vec<u8>,
        limit: usize,
        exceeded: bool,
    }
    impl Write for Capped {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.bytes.len().saturating_add(bytes.len()) > self.limit {
                self.exceeded = true;
                return Err(io::Error::other("encoded JSON exceeds the frame limit"));
            }
            let needed = self.bytes.len() + bytes.len();
            if needed > self.bytes.capacity() {
                let capacity = needed
                    .checked_next_power_of_two()
                    .unwrap_or(self.limit)
                    .min(self.limit);
                self.bytes
                    .try_reserve_exact(capacity - self.bytes.len())
                    .map_err(io::Error::other)?;
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut output = Capped {
        bytes: Vec::new(),
        limit,
        exceeded: false,
    };
    let result = serde_json::to_writer(&mut output, value);
    if output.exceeded {
        return Err(FrameError::TooLarge {
            size: limit.saturating_add(1),
            limit,
        });
    }
    result.map_err(FrameError::Json)?;
    Ok(output.bytes)
}
impl std::error::Error for FrameError {}
impl From<io::Error> for FrameError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

pub fn read_frame(input: &mut impl Read, limit: usize) -> Result<Vec<u8>, FrameError> {
    let mut header = [0; 8];
    input.read_exact(&mut header)?;
    let size = decode_header(header, limit)?;
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn decode_header(header: [u8; 8], limit: usize) -> Result<usize, FrameError> {
    if header[..4] != MAGIC {
        return Err(FrameError::ProtocolMismatch);
    }
    let size = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if size > limit {
        return Err(FrameError::TooLarge { size, limit });
    }
    Ok(size)
}

pub async fn read_frame_async(
    input: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
) -> Result<Vec<u8>, FrameError> {
    FrameReader::new(limit).receive(input).await
}

pub(crate) struct FrameReader {
    limit: usize,
    header: [u8; 8],
    header_read: usize,
    bytes: Vec<u8>,
    body_read: usize,
}

impl FrameReader {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            header: [0; 8],
            header_read: 0,
            bytes: Vec::new(),
            body_read: 0,
        }
    }

    fn body(&mut self) -> Result<&mut Vec<u8>, FrameError> {
        if self.bytes.is_empty() {
            self.bytes
                .resize(decode_header(self.header, self.limit)?, 0);
        }
        Ok(&mut self.bytes)
    }

    pub(crate) async fn receive(
        &mut self,
        input: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> Result<Vec<u8>, FrameError> {
        use tokio::io::AsyncReadExt;
        // read (unlike read_exact) is cancel-safe. Keep the cursor across an
        // interrupted async read so shutdown can finish one buffered frame.
        while self.header_read < self.header.len() {
            let count = input.read(&mut self.header[self.header_read..]).await?;
            if count == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            self.header_read += count;
        }
        loop {
            let offset = self.body_read;
            let bytes = self.body()?;
            if offset == bytes.len() {
                return Ok(std::mem::take(bytes));
            }
            let count = input.read(&mut bytes[offset..]).await?;
            if count == 0 {
                return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
            }
            self.body_read += count;
        }
    }

    /// The caller supplies an already nonblocking socket. WouldBlock is an
    /// incomplete frame, not a reason to wait for the peer.
    pub(crate) fn buffered(mut self, input: &mut impl Read) -> Result<Vec<u8>, FrameError> {
        input.read_exact(&mut self.header[self.header_read..])?;
        let offset = self.body_read;
        let body = self.body()?;
        input.read_exact(&mut body[offset..])?;
        Ok(std::mem::take(body))
    }
}

pub async fn write_frame_async(
    output: &mut (impl tokio::io::AsyncWrite + Unpin),
    bytes: &[u8],
    limit: usize,
) -> Result<(), FrameError> {
    use tokio::io::AsyncWriteExt;
    if bytes.len() > limit {
        return Err(FrameError::TooLarge {
            size: bytes.len(),
            limit,
        });
    }
    let size = u32::try_from(bytes.len()).map_err(|_| FrameError::TooLarge {
        size: bytes.len(),
        limit: u32::MAX as usize,
    })?;
    output.write_all(&MAGIC).await?;
    output.write_all(&size.to_be_bytes()).await?;
    output.write_all(bytes).await?;
    output.flush().await?;
    Ok(())
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };

    #[tokio::test]
    async fn gate2_minor6_buffered_drain_keeps_partial_header_and_body_cursors() {
        use tokio::io::AsyncWriteExt;
        let encoded = b"ZYN4\0\0\0\x04body";
        for split in [4, 10] {
            let (mut tx, mut rx) = tokio::io::duplex(64);
            tx.write_all(&encoded[..split]).await.unwrap();
            let mut frame = FrameReader::new(64);
            {
                let read = frame.receive(&mut rx);
                tokio::pin!(read);
                poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert_eq!(frame.buffered(&mut &encoded[split..]).unwrap(), b"body");
        }
    }
}

pub fn write_frame(output: &mut impl Write, bytes: &[u8], limit: usize) -> Result<(), FrameError> {
    if bytes.len() > limit {
        return Err(FrameError::TooLarge {
            size: bytes.len(),
            limit,
        });
    }
    let size = u32::try_from(bytes.len()).map_err(|_| FrameError::TooLarge {
        size: bytes.len(),
        limit: u32::MAX as usize,
    })?;
    output.write_all(&MAGIC)?;
    output.write_all(&size.to_be_bytes())?;
    output.write_all(bytes)?;
    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct CountBodyReads {
        header: Cursor<Vec<u8>>,
        body_reads: usize,
    }
    impl Read for CountBodyReads {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if self.header.position() == 8 {
                self.body_reads += 1;
                return Ok(0);
            }
            self.header.read(output)
        }
    }

    #[test]
    fn oversized_request_refuses_without_reading_the_body() {
        let mut header = MAGIC.to_vec();
        header.extend(4u32.to_be_bytes());
        let mut input = CountBodyReads {
            header: Cursor::new(header),
            body_reads: 0,
        };
        assert!(matches!(
            read_frame(&mut input, 3),
            Err(FrameError::TooLarge { size: 4, limit: 3 })
        ));
        assert_eq!(input.body_reads, 0);
    }
    #[test]
    fn oversized_reply_writes_no_partial_frame() {
        let mut output = Vec::new();
        assert!(matches!(
            write_frame(&mut output, b"four", 3),
            Err(FrameError::TooLarge { .. })
        ));
        assert!(output.is_empty());
    }
    #[test]
    fn a_v3_or_foreign_magic_never_reads_a_body() {
        let mut header = b"ZYN3".to_vec();
        header.extend(2u32.to_be_bytes());
        let mut input = CountBodyReads {
            header: Cursor::new(header),
            body_reads: 0,
        };
        assert!(matches!(
            read_frame(&mut input, 8),
            Err(FrameError::ProtocolMismatch)
        ));
        assert_eq!(input.body_reads, 0);
    }
    #[test]
    fn exact_request_and_reply_boundaries_round_trip() {
        for limit in [crate::core::MAX_REQUEST_BYTES, crate::core::MAX_REPLY_BYTES] {
            let input = vec![b'x'; limit];
            let mut output = Vec::new();
            write_frame(&mut output, &input, limit).unwrap();
            assert_eq!(read_frame(&mut Cursor::new(output), limit).unwrap(), input);
        }
    }
    #[test]
    fn a_truncated_header_is_an_io_failure_not_success() {
        assert!(matches!(
            read_frame(&mut Cursor::new(b"ZYN4"), 8),
            Err(FrameError::Io(_))
        ));
    }

    #[test]
    fn bounded_json_stops_before_building_an_oversized_payload_or_reply() {
        use serde::ser::SerializeSeq;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Many(AtomicUsize);
        impl serde::Serialize for Many {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(None)?;
                for _ in 0..10000 {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    seq.serialize_element("text")?;
                }
                seq.end()
            }
        }
        let value = Many(AtomicUsize::new(0));
        assert!(matches!(
            encode_json(&value, 1024),
            Err(FrameError::TooLarge { limit: 1024, .. })
        ));
        assert!(
            value.0.load(Ordering::SeqCst) < 1000,
            "serialization must stop at the cap, not allocate the whole reply and check later"
        );
        let bytes = encode_json(&serde_json::json!({"text":"alpha"}), 16).unwrap();
        assert_eq!(bytes, br#"{"text":"alpha"}"#);
    }
}
