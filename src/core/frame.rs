use std::io::{self, Read, Write};

const MAGIC: [u8; 4] = *b"ZYN4";

#[derive(Debug)]
pub enum FrameError {
    ProtocolMismatch,
    TooLarge { size: usize, limit: usize },
    Io(io::Error),
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProtocolMismatch => f.write_str("not a zynk v4 frame"),
            Self::TooLarge { size, limit } => write!(f, "frame size {size} exceeds limit {limit}"),
            Self::Io(error) => write!(f, "frame I/O failed: {error}"),
        }
    }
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
    if header[..4] != MAGIC {
        return Err(FrameError::ProtocolMismatch);
    }
    let size = u32::from_be_bytes([header[4], header[5], header[6], header[7]]) as usize;
    if size > limit {
        return Err(FrameError::TooLarge { size, limit });
    }
    let mut bytes = vec![0; size];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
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
}
