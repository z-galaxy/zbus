use std::{io, os::fd::BorrowedFd};

#[cfg(feature = "async-io")]
use async_process::{Child, ChildStdin, ChildStdout};

#[cfg(all(feature = "tokio", not(feature = "async-io")))]
use tokio::{
    io::{AsyncReadExt, ReadBuf},
    process::{Child, ChildStdin, ChildStdout},
};

use super::{ReadHalf, RecvmsgResult, Socket, Split, WriteHalf};

/// A Command stream socket.
///
/// This socket communicates with a spawned child process via its standard input
/// and output streams.
#[derive(Debug)]
pub(crate) struct Command {
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Command {
    fn into_split(self) -> (ChildStdout, ChildStdin) {
        (self.stdout, self.stdin)
    }
}

impl Socket for Command {
    type ReadHalf = ChildStdout;
    type WriteHalf = Stdin;

    fn split(self) -> Split<Self::ReadHalf, Self::WriteHalf> {
        let (read, write) = self.into_split();

        Split {
            read,
            write: Stdin(Some(write)),
        }
    }
}

impl TryFrom<&mut Child> for Command {
    type Error = crate::Error;

    fn try_from(child: &mut Child) -> Result<Self, Self::Error> {
        let stdin = child
            .stdin
            .take()
            .ok_or(crate::Error::Failure("child stdin not found".into()))?;

        let stdout = child
            .stdout
            .take()
            .ok_or(crate::Error::Failure("child stdout not found".into()))?;

        Ok(Command { stdin, stdout })
    }
}

/// The write half of a [`Command`].
///
/// A pipe can't be shut down as a socket can. So this half lets go of the pipe as it's closed. The
/// child process then comes to the end of its input.
#[derive(Debug)]
pub(crate) struct Stdin(Option<ChildStdin>);

#[async_trait::async_trait]
impl WriteHalf for Stdin {
    async fn sendmsg(&mut self, buf: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        let Some(stdin) = &mut self.0 else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the standard input of the child process is closed",
            ));
        };

        stdin.sendmsg(buf, fds).await
    }

    async fn close(&mut self) -> io::Result<()> {
        self.0 = None;

        Ok(())
    }
}

#[cfg(feature = "async-io")]
#[async_trait::async_trait]
impl ReadHalf for ChildStdout {
    async fn recvmsg(&mut self, buf: &mut [u8]) -> RecvmsgResult {
        match futures_lite::AsyncReadExt::read(&mut self, buf).await {
            Err(e) => Err(e),
            Ok(len) => {
                #[cfg(unix)]
                let ret = (len, vec![]);
                #[cfg(not(unix))]
                let ret = len;
                Ok(ret)
            }
        }
    }
}

#[cfg(all(feature = "tokio", not(feature = "async-io")))]
#[async_trait::async_trait]
impl ReadHalf for ChildStdout {
    async fn recvmsg(&mut self, buf: &mut [u8]) -> RecvmsgResult {
        let mut read_buf = ReadBuf::new(buf);
        self.read_buf(&mut read_buf).await.map(|_| {
            let ret = read_buf.filled().len();
            #[cfg(unix)]
            let ret = (ret, vec![]);

            ret
        })
    }
}

#[cfg(feature = "async-io")]
#[async_trait::async_trait]
impl WriteHalf for ChildStdin {
    async fn sendmsg(
        &mut self,
        buf: &[u8],
        #[cfg(unix)] fds: &[BorrowedFd<'_>],
    ) -> io::Result<usize> {
        #[cfg(unix)]
        if !fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fds cannot be sent with a command stream",
            ));
        }

        futures_lite::AsyncWriteExt::write(&mut self, buf).await
    }

    async fn close(&mut self) -> io::Result<()> {
        futures_lite::AsyncWriteExt::close(&mut self).await
    }
}

#[cfg(all(feature = "tokio", not(feature = "async-io")))]
#[async_trait::async_trait]
impl WriteHalf for ChildStdin {
    async fn sendmsg(
        &mut self,
        buf: &[u8],
        #[cfg(unix)] fds: &[BorrowedFd<'_>],
    ) -> io::Result<usize> {
        #[cfg(unix)]
        if !fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fds cannot be sent with a command stream",
            ));
        }

        tokio::io::AsyncWriteExt::write(&mut self, buf).await
    }

    async fn close(&mut self) -> io::Result<()> {
        tokio::io::AsyncWriteExt::shutdown(&mut self).await
    }
}

#[cfg(all(test, feature = "p2p"))]
mod tests {
    use std::process::Stdio;

    use ntest::timeout;
    use test_log::test;

    use super::{Child, Command};
    use crate::{Connection, Guid, conn::Builder, process};

    /// The input of the child process ends as the connection is closed, even if the program still
    /// has the connection.
    #[test]
    #[timeout(15000)]
    fn closing_the_connection_ends_the_input_of_the_child() {
        crate::utils::block_on(async {
            let (conn, cat) = connection_to_cat().await;

            conn.clone().close().await.unwrap();

            wait_for_exit(cat).await;
        });
    }

    /// The input also ends if the child process sends an invalid message, as that ends the
    /// connection.
    #[test]
    #[timeout(15000)]
    fn an_invalid_message_ends_the_input_of_the_child() {
        crate::utils::block_on(async {
            let (conn, cat) = connection_to_cat().await;

            {
                let mut write = conn.inner.socket_write.lock().await;
                write.sendmsg(&[0; 16], &[]).await.unwrap();
            }

            wait_for_exit(cat).await;
        });
    }

    /// A connection to `cat`, and the process itself. `cat` sends back what it gets, until its
    /// input ends.
    async fn connection_to_cat() -> (Connection, Child) {
        let mut cat = process::Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let socket = Command::try_from(&mut cat).unwrap();
        let conn = Builder::authenticated_socket(socket, Guid::generate())
            .unwrap()
            .p2p()
            .build()
            .await
            .unwrap();

        (conn, cat)
    }

    async fn wait_for_exit(mut child: Child) {
        #[cfg(feature = "async-io")]
        let status = child.status().await;
        #[cfg(not(feature = "async-io"))]
        let status = child.wait().await;

        assert!(status.unwrap().success());
    }
}
