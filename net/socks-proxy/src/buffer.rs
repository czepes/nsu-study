use std::io::{self, Read, Write};

pub const CAPACITY: usize = 64 * 1024;

pub struct Buffer {
    bytes: Box<[u8; CAPACITY]>,
    start: usize,
    end: usize,
}

impl Buffer {
    pub fn new() -> Self {
        Self {
            bytes: Box::new([0; CAPACITY]),
            start: 0,
            end: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn is_full(&self) -> bool {
        self.end - self.start == CAPACITY
    }

    pub fn append(&mut self, bytes: &[u8]) {
        self.compact();
        assert!(bytes.len() <= CAPACITY - self.end);
        self.bytes[self.end..self.end + bytes.len()].copy_from_slice(bytes);
        self.end += bytes.len();
    }

    fn compact(&mut self) {
        if self.start > 0 {
            self.bytes.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
    }

    pub fn read_from(&mut self, source: &mut impl Read) -> io::Result<bool> {
        self.compact();
        while self.end < CAPACITY {
            match source.read(&mut self.bytes[self.end..]) {
                Ok(0) => return Ok(true),
                Ok(count) => self.end += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    pub fn write_to(&mut self, target: &mut impl Write) -> io::Result<()> {
        while !self.is_empty() {
            match target.write(&self.bytes[self.start..self.end]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => self.start += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        self.start = 0;
        self.end = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct PartialWriter(Vec<u8>);

    impl Write for PartialWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.0.is_empty() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.0.extend_from_slice(&bytes[..3]);
            Ok(3)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn preserves_bytes_across_partial_writes_and_compaction() {
        let mut buffer = Buffer::new();
        buffer.append(b"abcdef");
        let mut partial = PartialWriter(Vec::new());
        buffer.write_to(&mut partial).unwrap();
        assert_eq!(partial.0, b"abc");
        buffer.append(b"ghi");
        let mut rest = Vec::new();
        buffer.write_to(&mut rest).unwrap();
        assert_eq!(rest, b"defghi");
        assert!(buffer.is_empty());
    }

    #[test]
    fn would_block_is_not_eof_and_preserves_buffered_bytes() {
        struct Waiting;
        impl Read for Waiting {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::WouldBlock.into())
            }
        }
        let mut buffer = Buffer::new();
        buffer.append(b"pending");
        assert!(!buffer.read_from(&mut Waiting).unwrap());
        let mut destination = Vec::new();
        buffer.write_to(&mut destination).unwrap();
        assert_eq!(destination, b"pending");
        assert!(buffer.read_from(&mut Cursor::new([])).unwrap());
    }

    #[test]
    fn stops_reading_at_capacity() {
        let mut buffer = Buffer::new();
        let mut source = Cursor::new(vec![42; CAPACITY + 1]);
        assert!(!buffer.read_from(&mut source).unwrap());
        assert!(buffer.is_full());
        assert_eq!(source.position(), CAPACITY as u64);
        let mut destination = Vec::new();
        buffer.write_to(&mut destination).unwrap();
        assert_eq!(destination, vec![42; CAPACITY]);
        assert!(buffer.read_from(&mut source).unwrap());
        buffer.write_to(&mut destination).unwrap();
        assert_eq!(destination.len(), CAPACITY + 1);
    }
}
