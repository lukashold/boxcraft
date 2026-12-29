//! A deliberately small, one-window *diagnostic* stream, not the production
//! guest-control protocol. Use only inside a verified SSH tunnel. The guest
//! and viewer never listen/connect beyond loopback and no input is forwarded.
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub const MAX_RGBA: usize = 32 * 1024 * 1024;
pub const MAX_SIDE: u32 = 4096;
pub const PAIR_LEN: usize = 32;
pub const TIMEOUT: Duration = Duration::from_secs(3);
pub const MAGIC: &[u8; 4] = b"BCW1";

pub fn endpoint(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub fn parse_port(s: &str) -> io::Result<u16> {
    s.parse::<u16>().ok().filter(|port| *port != 0).ok_or_else(|| invalid("Specify a nonzero loopback TCP port."))
}

pub fn valid_pair(code: &[u8]) -> bool {
    code.len() == PAIR_LEN && code.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// A whole-message deadline, including every short socket read or write.
pub struct DeadlineStream<'a> {
    stream: &'a mut TcpStream,
    until: Instant,
}

impl<'a> DeadlineStream<'a> {
    pub fn new(stream: &'a mut TcpStream, budget: Duration) -> Self {
        Self { stream, until: Instant::now() + budget.min(TIMEOUT) }
    }

    fn remaining(&self) -> io::Result<Duration> {
        let remaining = self.until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(io::Error::new(io::ErrorKind::TimedOut, "Guest window message deadline expired."))
        } else {
            Ok(remaining)
        }
    }
}

impl Read for DeadlineStream<'_> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(data)
    }
}

impl Write for DeadlineStream<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// The one-time capability is checked before any capture or frame transmission.
/// Use this only behind the independently authenticated SSH tunnel.
pub fn verify_pair(mut input: impl Read, expected: &[u8]) -> io::Result<()> {
    let mut supplied = Zeroizing::new([0u8; PAIR_LEN]);
    input.read_exact(&mut *supplied)?;
    if valid_pair(expected) && valid_pair(supplied.as_slice()) && bool::from(supplied.as_slice().ct_eq(expected)) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "Pairing failed; no frames sent."))
    }
}

pub fn frame_len(width: u32, height: u32) -> io::Result<usize> {
    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return Err(invalid("Window dimensions exceed the preview limit."));
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|bytes| *bytes <= MAX_RGBA)
        .ok_or_else(|| invalid("Window frame exceeds the preview limit."))?;
    Ok(bytes)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Record {
    Frame(Frame),
    Blank,
    Heartbeat,
    Closed,
}

pub fn write_hello(mut out: impl Write) -> io::Result<()> {
    out.write_all(MAGIC)
}

pub fn read_hello(mut input: impl Read) -> io::Result<()> {
    let mut magic = [0; 4];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("Not a compatible guest window probe."));
    }
    Ok(())
}

pub fn write_record(mut out: impl Write, record: &Record) -> io::Result<()> {
    match record {
        Record::Frame(frame) => {
            if frame.rgba.len() != frame_len(frame.width, frame.height)? {
                return Err(invalid("Frame length does not match window dimensions."));
            }
            out.write_all(&[1])?;
            out.write_all(&frame.width.to_be_bytes())?;
            out.write_all(&frame.height.to_be_bytes())?;
            out.write_all(&frame.rgba)
        }
        Record::Blank => out.write_all(&[2]),
        Record::Heartbeat => out.write_all(&[3]),
        Record::Closed => out.write_all(&[4]),
    }
}

pub fn read_record(mut input: impl Read) -> io::Result<Record> {
    let mut kind = [0];
    input.read_exact(&mut kind)?;
    match kind[0] {
        1 => {
            let mut size = [0; 8];
            input.read_exact(&mut size)?;
            let width = u32::from_be_bytes([size[0], size[1], size[2], size[3]]);
            let height = u32::from_be_bytes([size[4], size[5], size[6], size[7]]);
            let bytes = frame_len(width, height)?;
            let mut rgba = vec![0; bytes];
            input.read_exact(&mut rgba)?;
            Ok(Record::Frame(Frame { width, height, rgba }))
        }
        2 => Ok(Record::Blank),
        3 => Ok(Record::Heartbeat),
        4 => Ok(Record::Closed),
        _ => Err(invalid("Unknown window record.")),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Frame, Record, endpoint, frame_len, parse_port, read_hello, read_record, valid_pair, write_hello, write_record,
    };

    #[test]
    fn one_stream_updates_size_and_clears_the_window() {
        let records = [
            Record::Frame(Frame { width: 2, height: 1, rgba: vec![1; 8] }),
            Record::Heartbeat,
            Record::Frame(Frame { width: 1, height: 3, rgba: vec![2; 12] }),
            Record::Blank,
            Record::Closed,
        ];
        let mut bytes = Vec::new();
        write_hello(&mut bytes).unwrap();
        for record in &records {
            write_record(&mut bytes, record).unwrap();
        }
        let mut input = bytes.as_slice();
        read_hello(&mut input).unwrap();
        for record in records {
            assert_eq!(read_record(&mut input).unwrap(), record);
        }
        assert!(read_record(&mut input).is_err());
    }

    #[test]
    fn malformed_and_truncated_frames_fail_closed() {
        assert!(read_hello(b"BCW2".as_slice()).is_err());
        assert!(read_record([99u8].as_slice()).is_err());
        for (width, height) in [(0u32, 1u32), (u32::MAX, 1), (4096, 4096)] {
            let mut bytes = vec![1];
            bytes.extend_from_slice(&width.to_be_bytes());
            bytes.extend_from_slice(&height.to_be_bytes());
            assert!(read_record(bytes.as_slice()).is_err());
        }
        let record = Record::Frame(Frame { width: 2, height: 2, rgba: vec![0; 16] });
        let mut bytes = Vec::new();
        write_record(&mut bytes, &record).unwrap();
        for end in 0..bytes.len() {
            assert!(read_record(&bytes[..end]).is_err());
        }
        assert!(write_record(Vec::new(), &Record::Frame(Frame { width: 1, height: 1, rgba: vec![0; 3] })).is_err());
        assert!(frame_len(3840, 2160).is_ok());
    }

    #[test]
    fn endpoints_and_pair_codes_do_not_accept_hostnames_or_extra_data() {
        assert!(endpoint(42315).ip().is_loopback());
        assert!(parse_port("0").is_err());
        assert!(parse_port("192.168.1.1:42315").is_err());
        assert!(parse_port("65536").is_err());
        assert!(valid_pair(b"0123456789abcdef0123456789abcdef"));
        assert!(!valid_pair(b"0123456789abcdef0123456789abcdef\n"));
        assert!(!valid_pair(b"0123456789ABCDEF0123456789abcdef"));
    }
    #[test]
    fn only_the_exact_one_time_capability_is_accepted() {
        let token = b"0123456789abcdef0123456789abcdef";
        assert!(super::verify_pair(token.as_slice(), token).is_ok());
        let wrong = b"0123456789abcdef0123456789abcdee";
        assert_eq!(
            super::verify_pair(wrong.as_slice(), token).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(super::verify_pair(&token[..31], token).is_err());
    }

    #[test]
    fn an_expired_message_does_not_read_or_write_socket_bytes() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind(super::endpoint(0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let sender = std::net::TcpStream::connect(addr).unwrap();
        let (mut socket, _) = listener.accept().unwrap();
        let mut expired = super::DeadlineStream::new(&mut socket, std::time::Duration::ZERO);
        assert_eq!(expired.read(&mut [0]).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(expired.write(&[0]).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        drop(sender);
    }
}
