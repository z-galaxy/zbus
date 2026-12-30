use std::io::{Cursor, Seek, SeekFrom, Write};

use zbus::{
    FilePath,
    wire::{LE, serialized::Context, to_bytes, to_writer},
};

#[test]
fn writer_that_takes_a_few_bytes_at_once() {
    let value = ("a string", FilePath::from("/a/path"), 42_u64);
    let ctxt = Context::new(LE, 0);
    let mut writer = Partial(Cursor::new(vec![]));
    // SAFETY: There are no FDs in the value.
    let written = unsafe { to_writer(&mut writer, ctxt, &value) }.unwrap();

    let encoded = to_bytes(ctxt, &value).unwrap();
    assert_eq!(writer.0.get_ref(), encoded.bytes());
    assert_eq!(*written, encoded.len());
}

/// A writer that takes 3 bytes at most with each call to `write`.
struct Partial(Cursor<Vec<u8>>);

impl Write for Partial {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(&buf[..buf.len().min(3)])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Seek for Partial {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.0.seek(pos)
    }
}
