#[cfg(unix)]
#[test]
fn fd_value() {
    use std::os::fd::AsFd;
    use zbus::{Basic, Fd, wire::LE};

    let stdout = std::io::stdout();
    let fd = stdout.as_fd();
    fd_value_test!(LE, Fd::from(fd), 4, 4, 8);
}

// An FD is no structure. If it could serialize with the signature of one, the data would hold its
// number in this process, without the FD itself.
#[cfg(unix)]
#[test]
fn fd_with_signature_of_structure() {
    use std::os::fd::AsFd;
    use zbus::{
        Error, Fd,
        wire::{LE, serialized::Context, to_bytes_for_signature},
    };

    let stdout = std::io::stdout();
    let fd = Fd::from(stdout.as_fd());
    let error = to_bytes_for_signature(Context::new(LE, 0), "(h)", &fd).unwrap_err();

    assert!(matches!(error, Error::SignatureMismatch(..)), "{error:?}");
}
