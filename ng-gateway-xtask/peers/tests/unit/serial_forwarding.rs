//! With a real nonblocking PTY, both ready spans and empty spans are possible.
use super::Pending;
use rustix::io::Errno;

#[test]
fn interrupted_and_short_writes_preserve_each_unwritten_byte() {
    let mut frame = Pending {
        len: 5,
        ..Pending::default()
    };
    frame.bytes[..5].copy_from_slice(b"12345");
    for error in [Errno::AGAIN, Errno::INTR] {
        assert!(frame
            .push(|bytes| {
                assert_eq!(bytes, b"12345");
                Err(error)
            })
            .is_ok());
    }
    let mut output = Vec::new();
    for count in [1, 2, 1, 1] {
        let accepted = frame.push(|bytes| {
            output.extend_from_slice(&bytes[..count]);
            Ok(count)
        });
        assert!(accepted.is_ok());
    }
    assert_eq!(output, b"12345");
    assert!(frame.empty());
    frame.offset = 0;
    assert_eq!(frame.push(|_| Ok(0)), Err(Errno::IO));
    assert_eq!(frame.offset, 0);
}
