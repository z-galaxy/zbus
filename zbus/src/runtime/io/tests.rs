//! Tests for the socket every connection's I/O goes through.
//!
//! Anything here that needs a runtime is run under every one this build can make, since the
//! wrapper's whole purpose is to behave the same on all of them.

#[cfg(unix)]
use std::{
    collections::VecDeque,
    io::IoSlice,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::Arc,
};
#[cfg(all(target_os = "linux", feature = "handover"))]
use std::{pin::Pin, task::Poll};

use ntest::timeout;
use tokio::net::TcpSocket;

#[cfg(all(unix, any(feature = "default-rt", feature = "tokio")))]
use super::unix_socket_address;
#[cfg(unix)]
use super::{Reader, Recv, SocketOps, UnixOps, fds_dropped_error};
use super::{RegisteredIo, TcpOps};
#[cfg(unix)]
use crate::runtime::{Runtime, test_runtime::TestRuntime};
#[cfg(unix)]
use crate::{Fd, connection::socket::ReadHalf};
use crate::{
    Message,
    connection::socket::WriteHalf,
    runtime::{IoSource, test_runtime::under_every_runtime},
};

#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_partial_write_is_reported_as_success() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        // A send buffer far smaller than the write below is what makes the kernel take only part
        // of it.
        set_send_buffer_size(&left, 1024);
        let mut socket = half(&runtime, left, UnixOps);

        let written = socket.sendmsg(&[b'z'; 64 * 1024], &[]).await.unwrap();

        assert!(written > 0, "the write reported no progress at all");
        assert!(written < 64 * 1024, "the whole write fitted after all");
        drop(right);
    });
}

#[cfg(unix)]
#[test]
#[timeout(15000)]
fn file_descriptors_cross_a_unix_socket() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        let mut sender = half(&runtime, left, UnixOps);
        let receiver = half(&runtime, right, UnixOps);

        let (read_end, mut write_end) = std::io::pipe().unwrap();
        write_end.write_all(b"through the pipe").unwrap();
        drop(write_end);
        let read_end = OwnedFd::from(read_end);

        let written = sender
            .sendmsg(b"!", &[std::os::fd::AsFd::as_fd(&read_end)])
            .await
            .unwrap();
        assert_eq!(written, 1);

        let mut byte = [0; 1];
        let (read, mut fds) = receiver.recv(&mut byte).await.unwrap();
        assert_eq!(read, 1);
        assert_eq!(&byte, b"!");
        assert_eq!(fds.len(), 1, "the descriptor did not come with the byte");

        let mut through = String::new();
        std::fs::File::from(fds.remove(0))
            .read_to_string(&mut through)
            .unwrap();
        assert_eq!(through, "through the pipe");
    });
}

/// The file descriptors that come in over a unix socket are close-on-exec, so that no program that
/// the process executes inherits them.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn file_descriptors_come_in_close_on_exec() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        let mut sender = half(&runtime, left, UnixOps);
        let receiver = half(&runtime, right, UnixOps);
        let (read_end, _write_end) = std::io::pipe().unwrap();

        sender.sendmsg(b"!", &[read_end.as_fd()]).await.unwrap();
        let (_, fds) = receiver.recv(&mut [0; 1]).await.unwrap();

        assert_eq!(fds.len(), 1, "the descriptor did not come with the byte");
        // SAFETY: The call reads the flags of `fds[0]`, which stays open for as long as it lasts.
        let flags = unsafe { libc::fcntl(fds[0].as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "{}", std::io::Error::last_os_error());
        assert!(flags & libc::FD_CLOEXEC != 0, "{flags:#x}");
    });
}

/// A batch of messages goes in writes of several, each of which starts at a message, and a
/// message with file descriptors goes in one of its own, which they go with. Each message comes
/// out of the other end in order, with its own descriptors and no others.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_with_descriptors_goes_in_a_write_of_its_own() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        let ops = Recording::default();
        let writes = ops.writes.clone();
        let mut sender = half(&runtime, left, ops);
        let mut receiver = Reader::new(half(&runtime, right, UnixOps));
        // More messages without descriptors than a write takes, then one with, one without, and
        // another with.
        let (read_end, _write_end) = std::io::pipe().unwrap();
        let msgs: Vec<_> = (0..21u32)
            .map(|i| {
                let builder = Message::method_call("/", "Test");
                match i {
                    18 | 20 => builder.build(&(i, Fd::from(read_end.as_fd()))),
                    _ => builder.build(&i),
                }
                .unwrap()
            })
            .collect();

        sender.send_messages(&msgs).await.unwrap();

        assert_eq!(
            *writes.lock().unwrap(),
            [(16, 0), (2, 0), (1, 1), (1, 0), (1, 1)],
            "the writes were not split as expected, as (messages, descriptors)",
        );
        for (seq, sent) in msgs.iter().enumerate() {
            let received = receiver
                .receive_message(seq as u64, &mut vec![], &mut vec![])
                .await
                .unwrap();
            assert_eq!(&received.data()[..], &sent.data()[..]);
            assert_eq!(
                received.data().fds().len(),
                sent.data().fds().len(),
                "message {seq} came with descriptors other than its own",
            );
        }
    });
}

/// A write takes the messages after its first for as long as it has less than 16 KiB, so it ends
/// with the message that brings it to 16 KiB or more, which may be a big one after a small one,
/// while a message of 16 KiB or more that starts a write is the only one in it.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_write_ends_with_the_message_that_brings_it_to_16_kib() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        let ops = Recording::default();
        let writes = ops.writes.clone();
        let mut sender = half(&runtime, left, ops);
        let mut receiver = Reader::new(half(&runtime, right, UnixOps));
        let msgs: Vec<_> = [10, 4, 4, 10, 20, 20, 1]
            .into_iter()
            .map(|kib| {
                Message::method_call("/", "Test")
                    .build(&vec![0u8; kib * 1024])
                    .unwrap()
            })
            .collect();

        // A runtime may wait for the socket to be writable before each write, which a unix socket
        // only is while what it has queued is a quarter of its send buffer or less.
        let receive = async {
            for (seq, sent) in msgs.iter().enumerate() {
                let received = receiver
                    .receive_message(seq as u64, &mut vec![], &mut vec![])
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
            }
        };
        let (sent, ()) = futures_util::join!(sender.send_messages(&msgs), receive);

        sent.unwrap();
        assert_eq!(
            *writes.lock().unwrap(),
            [(3, 0), (2, 0), (1, 0), (1, 0)],
            "the writes were not split as expected, as (messages, descriptors)",
        );
    });
}

/// A batch the socket can't take in one write goes through all the same, the rest of each write
/// in the next one, wherever in a message the socket stopped taking it.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_batch_larger_than_the_send_buffer_goes_through_in_order() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        set_send_buffer_size(&left, 4096);
        let mut sender = half(&runtime, left, UnixOps);
        let mut receiver = Reader::new(half(&runtime, right, UnixOps));
        let msgs: Vec<_> = (0..40u8)
            .map(|i| {
                Message::method_call("/", "Test")
                    .build(&vec![i; 1000])
                    .unwrap()
            })
            .collect();

        let receive = async {
            for (seq, sent) in msgs.iter().enumerate() {
                let received = receiver
                    .receive_message(seq as u64, &mut vec![], &mut vec![])
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
            }
        };
        let (sent, ()) = futures_util::join!(sender.send_messages(&msgs), receive);

        sent.unwrap();
    });
}

/// Messages that are in the socket together come in with one read.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn messages_in_the_socket_together_come_in_with_one_read() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        let mut sender = half(&runtime, left, UnixOps);
        let ops = Trickle::default();
        let reads = ops.reads.clone();
        let mut receiver = Reader::new(half(&runtime, right, ops));
        let msgs: Vec<_> = (0..10u32)
            .map(|i| Message::method_call("/", "Test").build(&i).unwrap())
            .collect();

        sender.send_messages(&msgs).await.unwrap();

        for (seq, sent) in msgs.iter().enumerate() {
            let received = receiver
                .receive_message(seq as u64, &mut vec![], &mut vec![])
                .await
                .unwrap();
            assert_eq!(&received.data()[..], &sent.data()[..]);
        }
        assert_eq!(
            *reads.lock().unwrap(),
            1,
            "the messages took more than one read"
        );
    });
}

/// Messages come out whole and in order however the reads split them: through the middle of a
/// primary header, across the end of the buffer, or a few bytes at a time through a message that
/// is longer than the buffer.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn messages_come_out_whole_however_the_reads_split_them() {
    under_every_runtime(|runtime| async move {
        let (left, right) = UnixStream::pair().unwrap();
        let mut sender = half(&runtime, left, UnixOps);
        let mut receiver = Reader::new(half(
            &runtime,
            right,
            Trickle::with_sizes(&[1, 7, 30, 1000]),
        ));
        let msgs: Vec<_> = [0, 1000, 3, 5000, 200, 4000, 20_000, 1]
            .into_iter()
            .map(|len| {
                Message::method_call("/", "Test")
                    .build(&vec![len as u8; len])
                    .unwrap()
            })
            .collect();

        let receive = async {
            for (seq, sent) in msgs.iter().enumerate() {
                let received = receiver
                    .receive_message(seq as u64, &mut vec![], &mut vec![])
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
            }
        };
        let (sent, ()) = futures_util::join!(sender.send_messages(&msgs), receive);

        sent.unwrap();
    });
}

/// A message takes the file descriptors that came with it, and only those, whether a read brings
/// them along with the messages before it, or the messages after it that the same write carried.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_takes_its_own_descriptors_however_the_reads_split_them() {
    for sizes in [&[usize::MAX][..], &[1, 7, 30]] {
        under_every_runtime(|runtime| async move {
            let (left, right) = UnixStream::pair().unwrap();
            let mut sender = half(&runtime, left, UnixOps);
            let mut receiver = Reader::new(half(&runtime, right, Trickle::with_sizes(sizes)));
            let pipes: Vec<_> = (0..3).map(|i| pipe_with(&format!("pipe {i}"))).collect();
            // The writes are [0], [1, 2, 3] with the descriptor of pipe 0, and [4, 5] with those
            // of pipes 1 and 2.
            let msgs: Vec<_> = (0..6u32)
                .map(|i| {
                    let builder = Message::method_call("/", "Test");
                    match i {
                        1 => builder.build(&(i, Fd::from(pipes[0].as_fd()))),
                        4 => builder.build(&(
                            i,
                            Fd::from(pipes[1].as_fd()),
                            Fd::from(pipes[2].as_fd()),
                        )),
                        _ => builder.build(&i),
                    }
                    .unwrap()
                })
                .collect();

            sender.send_messages(&msgs).await.unwrap();

            let mut received_from = vec![];
            for (seq, sent) in msgs.iter().enumerate() {
                let received = receiver
                    .receive_message(seq as u64, &mut vec![], &mut vec![])
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
                received_from.push(
                    received
                        .data()
                        .fds()
                        .iter()
                        .map(|fd| read_from(fd.as_fd()))
                        .collect::<Vec<_>>(),
                );
            }
            let none: [&str; 0] = [];
            assert_eq!(
                received_from,
                [
                    &none[..],
                    &["pipe 0"],
                    &none,
                    &none,
                    &["pipe 1", "pipe 2"],
                    &none
                ],
                "the descriptors went with other messages than their own",
            );
        });
    }
}

/// A message takes the file descriptors that came with it however the kernel splits the writes
/// of the peer into reads. On Linux, the read that returns the descriptors may start with the data
/// written before them, and ends with the data written along with them, if not before. BSD-derived
/// kernels start that read with the data written along with them, and may go on with the data
/// written after it. A write may also carry messages without any after the one that they came
/// with, as `WriteHalf::send_messages` does.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_takes_its_own_descriptors_whichever_way_the_kernel_splits_the_writes() {
    // Each run of the script reads the same pipes, which are told apart by their inodes.
    let names = ["a", "b", "c"];
    let pipes = names.map(pipe_with);
    let inodes = pipes.each_ref().map(inode);
    // Message 1 comes with the descriptor of pipe a, and message 3 with those of pipes b and c.
    let msgs: Vec<_> = (0..4u32)
        .map(|i| {
            let builder = Message::method_call("/", "Test");
            match i {
                1 => builder.build(&(i, Fd::from(pipes[0].as_fd()))),
                3 => builder.build(&(i, Fd::from(pipes[1].as_fd()), Fd::from(pipes[2].as_fd()))),
                _ => builder.build(&i),
            }
            .unwrap()
        })
        .collect();
    let bytes = |range: std::ops::Range<usize>| -> Vec<u8> {
        msgs[range]
            .iter()
            .flat_map(|msg| msg.data().to_vec())
            .collect()
    };
    let (head, tail) = msgs[3].data().split_at(10);
    // Each read, as its bytes and the pipes whose descriptors come with it.
    let splits = [
        // Linux, with each message in a write of its own.
        vec![
            (bytes(0..2), &[0][..]),
            ([&bytes(2..3)[..], head].concat(), &[1, 2]),
            (tail.to_vec(), &[]),
        ],
        // BSD-derived kernels, with each message in a write of its own.
        vec![
            (bytes(0..1), &[][..]),
            (bytes(1..3), &[0]),
            (head.to_vec(), &[1, 2]),
            (tail.to_vec(), &[]),
        ],
        // Linux, with messages 1 and 2 in one write.
        vec![(bytes(0..3), &[0][..]), (bytes(3..4), &[1, 2])],
    ];

    for reads in &splits {
        under_every_runtime(|runtime| {
            let reads = reads
                .iter()
                .map(|(bytes, of)| {
                    let fds = of.iter().map(|i| pipes[*i].try_clone().unwrap());

                    (bytes.clone(), fds.collect())
                })
                .collect();
            let msgs = &msgs;

            async move {
                let (left, mut right) = UnixStream::pair().unwrap();
                // The reads don't take this byte, so the socket stays readable for any runtime
                // that waits for it to be before each read.
                right.write_all(b"!").unwrap();
                let mut receiver = Reader::new(half(&runtime, left, Scripted(Mutex::new(reads))));

                let mut received_from = vec![];
                for (seq, sent) in msgs.iter().enumerate() {
                    let received = receiver
                        .receive_message(seq as u64, &mut vec![], &mut vec![])
                        .await
                        .unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..]);
                    received_from.push(
                        received
                            .data()
                            .fds()
                            .iter()
                            .map(|fd| names[inodes.iter().position(|i| *i == inode(fd)).unwrap()])
                            .collect::<Vec<_>>(),
                    );
                }
                let none: [&str; 0] = [];
                assert_eq!(
                    received_from,
                    [&none[..], &["a"], &none, &["b", "c"]],
                    "the descriptors went with other messages than their own",
                );
            }
        });
    }
}

/// A message takes its file descriptors whichever of its bytes they come with, which the D-Bus
/// specification leaves to the sender, from the first to the last. The write that they come with
/// may even start with the end of the message before, which a read that ends with that message
/// takes in along with them.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_takes_descriptors_that_come_with_any_of_its_bytes() {
    // Each run reads the same pipes, which are told apart by their inodes.
    let names = ["a", "b"];
    let pipes = names.map(pipe_with);
    let inodes = pipes.each_ref().map(inode);
    // Message 0 is longer than the buffer of a reader, message 1 comes with the descriptor of
    // pipe a, and message 2 with that of pipe b.
    let msgs = [
        Message::method_call("/", "Test")
            .build(&vec![0u8; 6000])
            .unwrap(),
        Message::method_call("/", "Test")
            .build(&(1u32, Fd::from(pipes[0].as_fd())))
            .unwrap(),
        Message::method_call("/", "Test")
            .build(&(2u32, Fd::from(pipes[1].as_fd())))
            .unwrap(),
    ];
    let (start, end) = msgs[0].data().split_at(5000);
    let (header, body) = msgs[2].data().split_at(20);
    // Each write, as its bytes and the pipe whose descriptor comes with it: that of message 1
    // with the end of message 0, and that of message 2 with its body.
    let writes = [
        (start.to_vec(), None),
        ([end, &msgs[1].data()[..]].concat(), Some(0)),
        (header.to_vec(), None),
        (body.to_vec(), Some(1)),
    ];

    under_every_runtime(|runtime| {
        let reads = writes
            .iter()
            .map(|(bytes, pipe)| {
                let fds = pipe.iter().map(|i| pipes[*i].try_clone().unwrap());

                (bytes.clone(), fds.collect())
            })
            .collect();
        let msgs = &msgs;

        async move {
            let (left, mut right) = UnixStream::pair().unwrap();
            // The reads don't take this byte, so the socket stays readable for any runtime that
            // waits for it to be before each read.
            right.write_all(b"!").unwrap();
            let mut receiver = Reader::new(half(&runtime, left, Scripted(Mutex::new(reads))));

            let mut received_from = vec![];
            for (seq, sent) in msgs.iter().enumerate() {
                let received = receiver
                    .receive_message(seq as u64, &mut vec![], &mut vec![])
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
                received_from.push(
                    received
                        .data()
                        .fds()
                        .iter()
                        .map(|fd| names[inodes.iter().position(|i| *i == inode(fd)).unwrap()])
                        .collect::<Vec<_>>(),
                );
            }
            let none: [&str; 0] = [];
            assert_eq!(
                received_from,
                [&none[..], &["a"], &["b"]],
                "the descriptors went with other messages than their own",
            );
        }
    });
}

/// A message of an unknown type is ignored, along with the file descriptors that its header counts.
/// It doesn't matter whether the message fits in the buffer of a reader. The next message is
/// received with its own file descriptors.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_of_an_unknown_type_is_ignored() {
    let ignored = pipe_with("ignored");
    let taken = pipe_with("taken");
    let msg = Message::method_call("/", "Test")
        .build(&Fd::from(taken.as_fd()))
        .unwrap();

    for len in [10, 6000] {
        let unknown = Message::method_call("/", "Test")
            .build(&(vec![0u8; len], Fd::from(ignored.as_fd())))
            .unwrap();
        let mut unknown = unknown.data().to_vec();
        unknown[1] = 5;

        under_every_runtime(|runtime| {
            let reads = VecDeque::from([
                (unknown.clone(), vec![ignored.try_clone().unwrap()]),
                (msg.data().to_vec(), vec![taken.try_clone().unwrap()]),
            ]);
            let (msg, taken) = (&msg, &taken);

            async move {
                let (left, mut right) = UnixStream::pair().unwrap();
                // The reads don't take this byte, so the socket stays readable for any runtime
                // that waits for it to be before each read.
                right.write_all(b"!").unwrap();
                let mut receiver = Reader::new(half(&runtime, left, Scripted(Mutex::new(reads))));

                let received = receiver
                    .receive_message(0, &mut vec![], &mut vec![])
                    .await
                    .unwrap();

                assert_eq!(&received.data()[..], &msg.data()[..]);
                let inodes: Vec<_> = received.data().fds().iter().map(inode).collect();
                assert_eq!(
                    inodes,
                    [inode(taken)],
                    "the message took another descriptor"
                );
            }
        });
    }
}

/// File descriptors that no header counts wait for the messages after them to take them, but no
/// more than those of three reads, which is the most that a sender that counts them could have
/// wait.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn too_many_descriptors_that_no_header_counts_are_an_error() {
    let msg = Message::method_call("/", "Test")
        .build(&vec![0u8; 6000])
        .unwrap();

    for writes in [3, 4] {
        under_every_runtime(|runtime| {
            // The message is longer than the buffer of a reader, and comes in writes that each
            // come with a descriptor that its header doesn't count.
            let reads = msg
                .data()
                .chunks(msg.data().len().div_ceil(writes))
                .map(|bytes| (bytes.to_vec(), vec![pipe_with("")]))
                .collect();
            let msg = &msg;

            async move {
                let (left, mut right) = UnixStream::pair().unwrap();
                // The reads don't take this byte, so the socket stays readable for any runtime
                // that waits for it to be before each read.
                right.write_all(b"!").unwrap();
                let mut receiver = Reader::new(half(&runtime, left, Scripted(Mutex::new(reads))));

                let received = receiver.receive_message(0, &mut vec![], &mut vec![]).await;

                match writes {
                    3 => assert_eq!(&received.unwrap().data()[..], &msg.data()[..]),
                    _ => assert!(received.is_err(), "the fourth set of descriptors was taken"),
                }
            }
        });
    }
}

/// Where the kernel drops file descriptors that come along with a read, the messages before the
/// first one that then lacks some come out as ever, and that one fails with an error that says
/// why, rather than as a message that counts more descriptors than came with it.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_whose_descriptors_the_kernel_dropped_fails() {
    let pipe = pipe_with("");
    let before = Message::method_call("/", "Test").build(&1u32).unwrap();
    let lacking = Message::method_call("/", "Test")
        .build(&(Fd::from(pipe.as_fd()), Fd::from(pipe.as_fd())))
        .unwrap();
    let bytes = [&before.data()[..], &lacking.data()[..]].concat();

    under_every_runtime(|runtime| {
        // Of the two descriptors that came with both messages, for the second, one is left.
        let reads = VecDeque::from([(bytes.clone(), vec![pipe.try_clone().unwrap()])]);
        let before = &before;

        async move {
            let (left, mut right) = UnixStream::pair().unwrap();
            // The reads don't take this byte, so the socket stays readable for any runtime that
            // waits for it to be before each read.
            right.write_all(b"!").unwrap();
            let mut receiver = Reader::new(half(&runtime, left, CutOff::new(reads)));

            let received = receiver
                .receive_message(0, &mut vec![], &mut vec![])
                .await
                .unwrap();
            assert_eq!(&received.data()[..], &before.data()[..]);
            let error = receiver
                .receive_message(1, &mut vec![], &mut vec![])
                .await
                .unwrap_err();
            assert_fds_dropped(&error);
        }
    });
}

/// Once the kernel dropped file descriptors that came along with a read, those that come with the
/// reads after it are closed, as there is no telling which messages they are for: a message that
/// lost some of its own fails, rather than take those of the message after it.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn the_descriptors_after_those_that_the_kernel_dropped_are_closed() {
    let pipe = pipe_with("");
    let lacking = Message::method_call("/", "Test")
        .build(&(Fd::from(pipe.as_fd()), Fd::from(pipe.as_fd())))
        .unwrap();
    let next = Message::method_call("/", "Test")
        .build(&Fd::from(pipe.as_fd()))
        .unwrap();
    let (start, end) = lacking.data().split_at(lacking.data().len() / 2);
    let rest = [end, &next.data()[..]].concat();

    under_every_runtime(|runtime| {
        // The descriptor that comes with the next message is the only one of the read end of its
        // pipe, so a write to the other end tells whether it was closed.
        let (read_end, write_end) = std::io::pipe().unwrap();
        // Of the two descriptors that came with the start of the first message, one is left, and
        // that of the next message comes with the end of the first.
        let reads = VecDeque::from([
            (start.to_vec(), vec![pipe.try_clone().unwrap()]),
            (rest.clone(), vec![read_end.into()]),
        ]);

        async move {
            let (left, mut right) = UnixStream::pair().unwrap();
            // The reads don't take this byte, so the socket stays readable for any runtime that
            // waits for it to be before each read.
            right.write_all(b"!").unwrap();
            let mut receiver = Reader::new(half(&runtime, left, CutOff::new(reads)));

            let error = receiver
                .receive_message(0, &mut vec![], &mut vec![])
                .await
                .unwrap_err();

            assert_fds_dropped(&error);
            let error = (&write_end).write(b"!").unwrap_err();
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe,
                "the descriptor of the next message is open",
            );
        }
    });
}

/// What the handshake read past its end comes out first, and the rest from the socket after it,
/// even where it is more than the buffer holds.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn what_the_handshake_read_comes_out_first() {
    for lens in [[10, 20, 30], [3000, 3000, 3000]] {
        under_every_runtime(|runtime| async move {
            let (left, mut right) = UnixStream::pair().unwrap();
            let mut receiver = Reader::new(half(&runtime, left, UnixOps));
            let msgs: Vec<_> = lens
                .into_iter()
                .map(|len| {
                    Message::method_call("/", "Test")
                        .build(&vec![0u8; len])
                        .unwrap()
                })
                .collect();
            let bytes: Vec<u8> = msgs.iter().flat_map(|msg| msg.data().to_vec()).collect();
            // The handshake read up to halfway through the last message.
            let (handshake, socket) = bytes.split_at(bytes.len() - msgs[2].data().len() / 2);
            let mut already_received = handshake.to_vec();
            right.write_all(socket).unwrap();

            for (seq, sent) in msgs.iter().enumerate() {
                let received = receiver
                    .receive_message(seq as u64, &mut already_received, &mut vec![])
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &sent.data()[..]);
                assert!(already_received.is_empty());
            }
        });
    }
}

/// A socket that ends partway through a message ends its receipt with an error.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_socket_that_ends_in_a_message_is_an_error() {
    under_every_runtime(|runtime| async move {
        let (left, mut right) = UnixStream::pair().unwrap();
        let mut receiver = Reader::new(half(&runtime, left, UnixOps));
        let msg = Message::method_call("/", "Test").build(&0u32).unwrap();

        right.write_all(&msg.data()[..20]).unwrap();
        drop(right);

        receiver
            .receive_message(0, &mut vec![], &mut vec![])
            .await
            .unwrap_err();
    });
}

#[cfg(unix)]
#[test]
#[timeout(15000)]
fn readiness_written_before_registration_is_seen() {
    under_every_runtime(|runtime| async move {
        let (left, mut right) = UnixStream::pair().unwrap();
        // The bytes are there before the runtime is ever told about the socket, so a
        // registration has to find them whether it tries the read first or waits for a readiness
        // that has already happened.
        right.write_all(b"early").unwrap();
        let socket = half(&runtime, left, UnixOps);

        let mut buffer = [0; 5];
        let (read, _fds) = socket.recv(&mut buffer).await.unwrap();

        assert_eq!(&buffer[..read], b"early");
    });
}

#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_registration_is_dropped_before_its_source() {
    let (left, peer) = UnixStream::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    let runtime = Watching {
        inner: TestRuntime::new(),
        peer: Arc::new(peer),
        log: Arc::default(),
    };
    let log = runtime.log.clone();
    let socket = half(&Runtime::from_external(runtime), left, UnixOps);

    drop(socket);

    assert_eq!(
        log.lock().unwrap().as_slice(),
        ["the source is still open"],
        "the source was closed before the registration let go of it",
    );
}

/// A TCP connect reaches the listener, and hands back a socket that no longer blocks.
#[test]
#[timeout(15000)]
fn a_tcp_connect_reaches_the_listener_in_non_blocking_mode() {
    under_every_runtime(|runtime| async move {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();

        let source = runtime
            .connect_tcp(listener.local_addr().unwrap())
            .await
            .unwrap();

        // The address the listener sees the connection come from is the socket's own.
        let (_accepted, peer) = listener.accept().unwrap();
        assert_eq!(
            local_addr(&source),
            peer,
            "the connection reached some other socket",
        );
        assert_non_blocking(&source);
    });
}

/// A TCP connect that is turned away reports why.
#[test]
#[timeout(15000)]
fn a_refused_tcp_connect_reports_the_socket_error() {
    under_every_runtime(|runtime| async move {
        let refused = RefusedPort::on(Ipv4Addr::LOCALHOST.into());

        let error = runtime.connect_tcp(refused.address()).await.unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
    });
}

/// The socket a connect hands back is one the connection can register for its traffic.
///
/// A runtime that watched the socket to wait for the connect has to have let go of it by then, or
/// it turns the connection's registration away.
#[test]
#[timeout(15000)]
fn a_connected_socket_carries_traffic_once_registered() {
    under_every_runtime(|runtime| async move {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let source = runtime
            .connect_tcp(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        let mut socket = Arc::new(RegisteredIo::new(&runtime, source, TcpOps).unwrap());

        accepted.write_all(b"ping").unwrap();
        let mut buffer = [0; 4];
        let received = socket.recv(&mut buffer).await.unwrap();
        // Only unix sockets bring file descriptors along.
        #[cfg(unix)]
        let (received, _fds) = received;
        assert_eq!(&buffer[..received], b"ping");

        #[cfg(unix)]
        socket.sendmsg(b"pong", &[]).await.unwrap();
        #[cfg(not(unix))]
        socket.sendmsg(b"pong").await.unwrap();
        accepted.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, b"pong");
    });
}

/// A batch of messages crosses a TCP stream as it is.
#[test]
#[timeout(15000)]
fn a_batch_of_messages_crosses_a_tcp_stream() {
    under_every_runtime(|runtime| async move {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let source = runtime
            .connect_tcp(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        let mut socket = Arc::new(RegisteredIo::new(&runtime, source, TcpOps).unwrap());
        let msgs: Vec<_> = (0..20u32)
            .map(|i| Message::method_call("/", "Test").build(&i).unwrap())
            .collect();

        socket.send_messages(&msgs).await.unwrap();

        let sent: Vec<u8> = msgs.iter().flat_map(|msg| msg.data().to_vec()).collect();
        let mut received = vec![0; sent.len()];
        accepted.read_exact(&mut received).unwrap();
        assert_eq!(received, sent);
    });
}

/// A unix connect reaches the listener, and hands back a socket that no longer blocks.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_unix_connect_reaches_the_listener_in_non_blocking_mode() {
    under_every_runtime(|runtime| async move {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("socket");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        let source = runtime.connect_unix(&path).await.unwrap();

        // A byte written at the other end that comes out of the socket is what says the two ends
        // are joined, since neither end of a connection to a path names the other.
        let (mut accepted, _) = listener.accept().unwrap();
        accepted.write_all(b"!").unwrap();
        assert_eq!(read(&source, &mut [0; 1]).unwrap(), 1);
        assert_non_blocking(&source);
    });
}

/// A path too long to be a socket address is the connect's error, not a panic or a hang.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_unix_path_too_long_for_an_address_is_the_connects_error() {
    under_every_runtime(|runtime| async move {
        let path = "a".repeat(4096);

        let error = runtime
            .connect_unix(std::path::Path::new(&path))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    });
}

/// A path that starts with a zero byte names a socket in the abstract namespace by the rest of it.
///
/// The name may hold zero bytes of its own, and has no file behind it.
#[cfg(all(target_os = "linux", any(feature = "default-rt", feature = "tokio")))]
#[test]
fn a_leading_zero_byte_makes_the_address_an_abstract_name() {
    use std::{
        ffi::OsStr,
        os::{linux::net::SocketAddrExt, unix::ffi::OsStrExt},
        path::Path,
    };

    let path = Path::new(OsStr::from_bytes(b"\0zbus\0name"));

    let address = unix_socket_address(path).unwrap();

    assert_eq!(address.as_abstract_name(), Some(&b"zbus\0name"[..]));
    assert_eq!(address.as_pathname(), None);
}

/// Any other path is the path of the file the socket is bound to.
#[cfg(all(unix, any(feature = "default-rt", feature = "tokio")))]
#[test]
fn a_path_makes_the_address_a_pathname() {
    use std::path::Path;

    let address = unix_socket_address(Path::new("/run/user/1000/bus")).unwrap();

    assert_eq!(address.as_pathname(), Some(Path::new("/run/user/1000/bus")));
}

/// A zero byte anywhere but the start of a path, and a path too long for an address, are invalid
/// input.
#[cfg(all(unix, any(feature = "default-rt", feature = "tokio")))]
#[test]
fn a_path_that_cannot_be_an_address_is_invalid_input() {
    use std::path::Path;

    for path in [Path::new("/run/\0bus"), Path::new(&"a".repeat(4096))] {
        let error = unix_socket_address(path).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

/// A name in the abstract namespace is reached by a path that starts with a zero byte.
#[cfg(target_os = "linux")]
#[test]
#[timeout(15000)]
fn a_unix_connect_reaches_an_abstract_socket() {
    use std::{
        ffi::OsString,
        os::{
            linux::net::SocketAddrExt,
            unix::{
                ffi::OsStringExt,
                net::{SocketAddr, UnixListener},
            },
        },
        path::PathBuf,
    };

    under_every_runtime(|runtime| async move {
        // A name of this process's own: the listener is gone before the next runtime's turn, but
        // another test binary may well be running beside this one.
        let name = format!("zbus-test-unix-connect-{}", std::process::id());
        let listener =
            UnixListener::bind_addr(&SocketAddr::from_abstract_name(&name).unwrap()).unwrap();
        let mut path = vec![0];
        path.extend_from_slice(name.as_bytes());

        let source = runtime
            .connect_unix(&PathBuf::from(OsString::from_vec(path)))
            .await
            .unwrap();

        listener.accept().unwrap();
        let peer = peer_addr(&source).unwrap();
        assert_eq!(peer.as_abstract_name(), Some(name.as_bytes()));
    });
}

/// A unix connect to a listener with no room left for it is made once the listener has some.
///
/// A blocking connect waits in the kernel for that on Linux and Android, which is what makes the
/// connect here pending in the meantime. Elsewhere the kernel turns the connection away instead.
#[cfg(any(target_os = "android", target_os = "linux"))]
#[test]
#[timeout(15000)]
fn a_unix_connect_to_a_full_backlog_is_made_once_the_listener_accepts() {
    under_every_runtime(|runtime| async move {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("socket");
        let listener = listener_with_room_for_one(&path);

        // The listener's one place is taken from here on, so a further connection has to wait
        // until it accepts this one.
        let _queued = runtime.connect_unix(&path).await.unwrap();
        let mut pending = std::pin::pin!(runtime.connect_unix(&path));
        assert!(
            futures_lite::future::poll_once(pending.as_mut())
                .await
                .is_none(),
            "the connection was made before the listener had room for it",
        );

        let _accepted = listener.accept().unwrap();
        let source = pending.await.unwrap();

        assert!(
            peer_addr(&source).is_ok(),
            "the connection was reported without a peer at the other end",
        );
    });
}

/// A message longer than the buffer of a reader comes out whole however often the call that
/// receives it is dropped while it waits for more of the message, and another made in its place,
/// both where the reads take in what the socket holds and where they take in a few bytes at a
/// time.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_long_message_comes_out_whole_from_calls_dropped_while_they_wait() {
    under_every_runtime(|runtime| receive_long_dropping_every_wait(runtime, UnixOps));
    under_every_runtime(|runtime| {
        receive_long_dropping_every_wait(runtime, Trickle::with_sizes(&[1, 7, 30, 1000]))
    });
}

/// Receives a message of 10 KiB through a reader over `ops`, which the peer writes in three
/// pieces, the next of them each time a call pends. Each call is polled once, and dropped if it
/// pends, and the waker that it left behind is what has another made in its place.
#[cfg(unix)]
async fn receive_long_dropping_every_wait<O>(runtime: Runtime, ops: O)
where
    O: SocketOps,
{
    let (left, mut right) = UnixStream::pair().unwrap();
    let mut receiver = Reader::new(half(&runtime, left, ops));
    let msg = Message::method_call("/", "Test")
        .build(&vec![7u8; 10 * 1024])
        .unwrap();
    let mut pieces = msg.data().chunks(msg.data().len().div_ceil(3));
    right.write_all(pieces.next().unwrap()).unwrap();

    let mut dropped = 0;
    let received = std::future::poll_fn(|cx| {
        let polled = receiver
            .receive_message(0, &mut vec![], &mut vec![])
            .as_mut()
            .poll(cx);
        if polled.is_pending() {
            dropped += 1;
            if let Some(piece) = pieces.next() {
                right.write_all(piece).unwrap();
            }
        }

        polled
    })
    .await
    .unwrap();

    assert_eq!(&received.data()[..], &msg.data()[..]);
    assert!(
        dropped >= 2,
        "the message came out before the rest of it was written"
    );
}

/// The allocation of a message longer than the buffer of a reader grows as the message comes in, up
/// to the length of the message.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_long_message_takes_memory_as_it_comes_in() {
    let msg = Message::method_call("/", "Test")
        .build(&vec![7u8; 1024 * 1024])
        .unwrap();

    under_every_runtime(|runtime| {
        let msg = &msg;

        async move {
            let rooms = Arc::new(Mutex::new(vec![]));
            let script = VecDeque::from([(msg.data().to_vec(), vec![])]);
            let ops = Rooms(Scripted(Mutex::new(script)), rooms.clone());
            let (mut reader, _peer) = scripted(&runtime, ops);

            let received = reader
                .receive_message(0, &mut vec![], &mut vec![])
                .await
                .unwrap();

            assert_eq!(&received.data()[..], &msg.data()[..]);
            // Each read fills the room that it's given.
            let mut have = 0;
            for room in &*rooms.lock().unwrap() {
                assert!(
                    *room <= have.max(256 * 1024),
                    "{room} bytes of room, with {have} bytes of the message in",
                );
                have += room;
            }
            assert_eq!(have, msg.data().len(), "the message has room left over");
        }
    });
}

/// What a reader read and is yet to return in a message is what it hands over: exactly the bytes
/// that are yet to be taken as messages, and the file descriptors that wait, all of their sets in
/// one list, in the order that they came in. That holds wherever the reader is stopped: by
/// dropping a call that waits for the rest of a primary header, of a body or of a message longer
/// than its buffer, or between calls, with whole messages in its buffer. The reader that was
/// stopped takes back what it handed over, yields the messages that are whole in it, and hands over
/// the rest once stopped again. A reader that takes over that rest, over a socket that carries what
/// follows it, yields the messages that are left. All of them come with the same descriptors as
/// from a reader that was never stopped.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn a_reader_hands_over_what_it_is_yet_to_return() {
    // Each run reads the same pipes, which are told apart by their inodes.
    let names = ["a", "b", "c", "d", "e"];
    let pipes = names.map(pipe_with);
    let inodes = pipes.each_ref().map(inode);
    let fd = |i: usize| Fd::from(pipes[i].as_fd());
    // Message 0 counts the descriptor of pipe a, message 1 those of pipes b and c, message 2
    // none, message 3 that of pipe d, and message 4, which is longer than the buffer of a reader,
    // that of pipe e.
    let msgs = [
        Message::method_call("/", "Test")
            .build(&(0u32, fd(0)))
            .unwrap(),
        Message::method_call("/", "Test")
            .build(&(1u32, fd(1), fd(2)))
            .unwrap(),
        Message::method_call("/", "Test").build(&2u32).unwrap(),
        Message::method_call("/", "Test")
            .build(&(3u32, fd(3)))
            .unwrap(),
        Message::method_call("/", "Test")
            .build(&(fd(4), vec![4u8; 6000]))
            .unwrap(),
    ];
    let bytes: Vec<u8> = msgs.iter().flat_map(|msg| msg.data().to_vec()).collect();
    // Where each message starts in `bytes`, and where the last one ends.
    let mut at = vec![0];
    for msg in &msgs {
        at.push(at.last().unwrap() + msg.data().len());
    }
    let stops = [
        // In the primary header of message 1.
        Stop {
            reads: &[
                (at[1], &[0]),
                (at[1] + 10, &[1, 2]),
                (at[2], &[]),
                (at[4], &[3]),
                (at[5], &[4]),
            ],
            made: 2,
            out: 1,
            waits: true,
        },
        // In the body of message 1, whose descriptors come in two sets.
        Stop {
            reads: &[
                (at[1], &[0]),
                (at[1] + 20, &[1]),
                (at[2] - 4, &[2]),
                (at[2], &[]),
                (at[4], &[3]),
                (at[5], &[4]),
            ],
            made: 3,
            out: 1,
            waits: true,
        },
        // In message 4, which is longer than the buffer.
        Stop {
            reads: &[
                (at[1], &[0]),
                (at[2], &[1, 2]),
                (at[4], &[3]),
                (at[4] + 1000, &[4]),
                (at[4] + 5000, &[]),
                (at[5], &[]),
            ],
            made: 5,
            out: 4,
            waits: true,
        },
        // Between calls, with messages 1 to 3 whole in the buffer, which one read brought along
        // with message 0, and with all of their descriptors.
        Stop {
            reads: &[(at[4], &[0, 1, 2, 3]), (at[5], &[4])],
            made: 1,
            out: 1,
            waits: false,
        },
    ];

    for stop in stops {
        let Stop {
            reads,
            made,
            out,
            waits,
        } = stop;
        under_every_runtime(|runtime| {
            // The reads of `reads[range]`, each of which starts where the one before it ends.
            let script = |range: std::ops::Range<usize>| -> VecDeque<_> {
                let mut start = range.start.checked_sub(1).map_or(0, |i| reads[i].0);

                reads[range]
                    .iter()
                    .map(|(end, of)| {
                        let fds = of.iter().map(|i| pipes[*i].try_clone().unwrap());
                        let read = (bytes[start..*end].to_vec(), fds.collect());
                        start = *end;

                        read
                    })
                    .collect()
            };
            let all = script(0..reads.len());
            let (before, after) = (script(0..made), script(made..reads.len()));
            let name = |fd: &dyn AsFd| names[inodes.iter().position(|i| *i == inode(&fd)).unwrap()];
            let describe = move |msg: Message| {
                let fds = msg
                    .data()
                    .fds()
                    .iter()
                    .map(|fd| name(fd))
                    .collect::<Vec<_>>();

                (msg.data().to_vec(), fds)
            };
            let (msgs, bytes, at) = (&msgs, &bytes, &at);

            async move {
                let (mut uninterrupted, _peer) = scripted(&runtime, Scripted(Mutex::new(all)));
                let mut expected = vec![];
                for seq in 0..msgs.len() {
                    let received = uninterrupted
                        .receive_message(seq as u64, &mut vec![], &mut vec![])
                        .await
                        .unwrap();
                    expected.push(describe(received));
                }
                let none: [&str; 0] = [];
                assert_eq!(
                    expected.iter().map(|(_, fds)| &fds[..]).collect::<Vec<_>>(),
                    [&["a"][..], &["b", "c"], &none, &["d"], &["e"]],
                    "the descriptors went with other messages than their own",
                );

                let stalled = Arc::new(AtomicBool::new(false));
                let ops = Stalling(Scripted(Mutex::new(before)), stalled.clone());
                let (mut stopped, _peer) = scripted(&runtime, ops);
                assert!(stopped.can_take_unread());
                let mut received = vec![];
                for seq in 0..out {
                    let msg = stopped
                        .receive_message(seq as u64, &mut vec![], &mut vec![])
                        .await
                        .unwrap();
                    received.push(describe(msg));
                }
                if waits {
                    let (mut bytes, mut fds) = (vec![], vec![]);
                    let call = stopped.receive_message(out as u64, &mut bytes, &mut fds);
                    drop_once_stalled(call, &stalled).await;
                }
                let (mut unread, mut unread_fds) = (vec![], vec![]);
                stopped.take_unread(&mut unread, &mut unread_fds);
                let (mut again, mut again_fds) = (vec![], vec![]);
                stopped.take_unread(&mut again, &mut again_fds);
                assert!(
                    again.is_empty() && again_fds.is_empty(),
                    "the reader kept what it handed over",
                );

                // What the reader hands over once it has returned the messages before message
                // `from`: the bytes from where that one starts, and the descriptors that came in
                // and that none of the messages before it took.
                let end = reads[made - 1].0;
                let handed_over = |unread: &[u8], unread_fds: &[OwnedFd], from: usize| {
                    assert_eq!(unread, &bytes[at[from]..end]);
                    let came_in = reads[..made]
                        .iter()
                        .flat_map(|(_, of)| of.iter().map(|i| names[*i]));
                    let taken: usize = msgs[..from].iter().map(|msg| msg.data().fds().len()).sum();
                    assert_eq!(
                        unread_fds.iter().map(|fd| name(fd)).collect::<Vec<_>>(),
                        came_in.skip(taken).collect::<Vec<_>>(),
                        "the descriptors that wait were not handed over in the order they came in",
                    );
                };
                handed_over(&unread, &unread_fds, out);

                // The reader that was stopped takes back what it handed over, as a connection
                // that goes on over the same halves does, and yields the messages that are whole
                // in it. Stopped again, while it waits for more, it hands over what is left.
                let whole = (out..msgs.len()).take_while(|i| at[i + 1] <= end).count();
                let resumed = out + whole;
                for seq in out..resumed {
                    let msg = stopped
                        .receive_message(seq as u64, &mut unread, &mut unread_fds)
                        .await
                        .unwrap();
                    received.push(describe(msg));
                }
                // The flag stays set if a call was dropped before, as the peer sends nothing more
                // either way, so this one may be dropped as soon as it waits. That is after it
                // took back what it was given, which it does before it waits for anything.
                let call = stopped.receive_message(resumed as u64, &mut unread, &mut unread_fds);
                drop_once_stalled(call, &stalled).await;
                stopped.take_unread(&mut unread, &mut unread_fds);
                handed_over(&unread, &unread_fds, resumed);

                let (mut taking_over, _peer) = scripted(&runtime, Scripted(Mutex::new(after)));
                for seq in resumed..msgs.len() {
                    let msg = taking_over
                        .receive_message(seq as u64, &mut unread, &mut unread_fds)
                        .await
                        .unwrap();
                    received.push(describe(msg));
                }
                assert_eq!(received, expected);
            }
        });
    }
}

/// Where a reader is stopped, in [`a_reader_hands_over_what_it_is_yet_to_return`].
#[cfg(all(target_os = "linux", feature = "handover"))]
struct Stop<'a> {
    /// The reads, each as where in the bytes of the messages it ends, and the pipes whose
    /// descriptors come with it.
    reads: &'a [(usize, &'a [usize])],
    /// How many of the reads the reader makes before it is stopped.
    made: usize,
    /// How many messages the reader returns before it is stopped.
    out: usize,
    /// Whether the reader is stopped by dropping a call that waits, rather than between calls.
    waits: bool,
}

/// The file descriptors that a reader takes over wait as one set, however many sets they waited
/// in where they were handed over. Two more sets may then come in for them to wait with, and a
/// fourth is an error, as with the sets that come with the reads of a reader of its own.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn descriptors_taken_over_wait_as_one_set() {
    let msg = Message::method_call("/", "Test")
        .build(&vec![0u8; 6000])
        .unwrap();

    for more in [2, 3] {
        under_every_runtime(|runtime| {
            // The message is longer than the buffer of a reader, and comes in reads that each come
            // with a descriptor that its header doesn't count. The reader that is stopped makes the
            // first two.
            let mut reads: VecDeque<_> = msg
                .data()
                .chunks(msg.data().len().div_ceil(2 + more))
                .map(|bytes| (bytes.to_vec(), vec![pipe_with("")]))
                .collect();
            let rest = reads.split_off(2);
            let msg = &msg;

            async move {
                let stalled = Arc::new(AtomicBool::new(false));
                let ops = Stalling(Scripted(Mutex::new(reads)), stalled.clone());
                let (mut stopped, _peer) = scripted(&runtime, ops);
                let (mut bytes, mut fds) = (vec![], vec![]);
                let call = stopped.receive_message(0, &mut bytes, &mut fds);
                drop_once_stalled(call, &stalled).await;
                let (mut unread, mut unread_fds) = (vec![], vec![]);
                stopped.take_unread(&mut unread, &mut unread_fds);
                assert_eq!(unread_fds.len(), 2);
                let (mut again, mut again_fds) = (vec![], vec![]);
                stopped.take_unread(&mut again, &mut again_fds);
                assert!(
                    again.is_empty() && again_fds.is_empty(),
                    "the reader kept what it handed over",
                );

                let (mut taking_over, _peer) = scripted(&runtime, Scripted(Mutex::new(rest)));
                let received = taking_over
                    .receive_message(0, &mut unread, &mut unread_fds)
                    .await;

                match more {
                    2 => assert_eq!(&received.unwrap().data()[..], &msg.data()[..]),
                    _ => assert!(
                        matches!(
                            &received,
                            Err(crate::Error::InputOutput(e))
                                if e.kind() == std::io::ErrorKind::InvalidData
                        ),
                        "{received:?}",
                    ),
                }
            }
        });
    }
}

/// A reader that takes over the start of a message longer than its buffer reads the rest of it
/// straight into an allocation of the message's own: the one that it takes over, if it takes
/// nothing else over, or else one that the start moves into, out of the buffer, which grew to hold
/// what the reader took over and then gives that room back. Either way, the read after the message
/// has no more room than that of a reader that took nothing over.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn the_start_of_a_long_message_taken_over_is_read_into_an_allocation_of_its_own() {
    let long = Message::method_call("/", "Test")
        .build(&vec![0u8; 64 * 1024])
        .unwrap();
    let short = Message::method_call("/", "Test").build(&()).unwrap();
    let taken_over = 32 * 1024;

    under_every_runtime(|runtime| {
        let (long, short) = (&long, &short);

        async move {
            let buffer = room_of_a_fresh_reader(&runtime, short).await;
            assert!(
                buffer < taken_over,
                "the buffer of a reader holds {buffer} bytes"
            );

            // Whether a whole message comes before the start of the long one.
            for before in [false, true] {
                let rooms = Arc::new(Mutex::new(vec![]));
                let script = VecDeque::from([
                    (long.data()[taken_over..].to_vec(), vec![]),
                    (short.data().to_vec(), vec![]),
                ]);
                let ops = Rooms(Scripted(Mutex::new(script)), rooms.clone());
                let (mut reader, _peer) = scripted(&runtime, ops);
                let mut unread = long.data()[..taken_over].to_vec();
                let mut sent = vec![long, short];
                if before {
                    unread.splice(..0, short.data().iter().copied());
                    sent.insert(0, short);
                }
                for (seq, sent) in sent.into_iter().enumerate() {
                    let received = reader
                        .receive_message(seq as u64, &mut unread, &mut vec![])
                        .await
                        .unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..], "before: {before}");
                }

                // The first read is into the allocation of the long message, the second into the
                // buffer.
                let rest = long.data().len() - taken_over;
                assert_eq!(*rooms.lock().unwrap(), [rest, buffer], "before: {before}");
            }
        }
    });
}

/// A reader hands over the buffer that it reads into, room and all, with what it holds moved to
/// its start, rather than a copy of what it holds, where nothing comes before that. It hands over
/// the allocation of a message longer than its buffer that it was stopped in the middle of as it
/// is too, with room for the rest of the message, which a reader that takes it over reads the rest
/// into: the message that it yields is in that very allocation.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn a_reader_hands_its_buffer_over_as_it_is() {
    let short = Message::method_call("/", "Test")
        .build(&vec![0u8; 100])
        .unwrap();
    let long = Message::method_call("/", "Test")
        .build(&vec![0u8; 64 * 1024])
        .unwrap();

    under_every_runtime(|runtime| {
        let (short, long) = (&short, &long);

        async move {
            // Where the reader is stopped in each message.
            for (msg, at) in [(short, 10), (long, 32 * 1024)] {
                let stalled = Arc::new(AtomicBool::new(false));
                let script = VecDeque::from([(msg.data()[..at].to_vec(), vec![])]);
                let ops = Stalling(Scripted(Mutex::new(script)), stalled.clone());
                let (mut stopped, _peer) = scripted(&runtime, ops);
                let (mut bytes, mut fds) = (vec![], vec![]);
                let call = stopped.receive_message(0, &mut bytes, &mut fds);
                drop_once_stalled(call, &stalled).await;
                let (mut unread, mut fds) = (vec![], vec![]);

                stopped.take_unread(&mut unread, &mut fds);

                assert_eq!(unread, &msg.data()[..at]);
                assert!(
                    unread.capacity() > at,
                    "the reader handed over a copy of what it read"
                );
                let allocation = unread.as_ptr();
                let rest = VecDeque::from([(msg.data()[at..].to_vec(), vec![])]);
                let (mut taking_over, _peer) = scripted(&runtime, Scripted(Mutex::new(rest)));
                let received = taking_over
                    .receive_message(0, &mut unread, &mut fds)
                    .await
                    .unwrap();
                assert_eq!(&received.data()[..], &msg.data()[..]);
                if at > 10 {
                    assert_eq!(
                        received.data().as_ptr(),
                        allocation,
                        "the message was copied"
                    );
                }
            }
        }
    });
}

/// A reader that handed its buffer over, and isn't given back what it held, as nothing else does,
/// reads on into a new buffer.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn a_reader_that_handed_its_buffer_over_reads_into_a_new_one() {
    under_every_runtime(|runtime| async move {
        let (ours, peer) = UnixStream::pair().unwrap();
        let probe = ours.try_clone().unwrap();
        let mut reader = Reader::new(half(&runtime, ours, UnixOps));
        let msg = Message::method_call("/", "Test").build(&()).unwrap();
        (&peer).write_all(&msg.data()[..10]).unwrap();
        let (mut bytes, mut fds) = (vec![], vec![]);
        {
            let mut call = reader.receive_message(0, &mut bytes, &mut fds);
            while unread_len(&probe) > 0 {
                let received = futures_lite::future::poll_once(&mut call).await;
                assert!(received.is_none(), "a message came out of part of one");
                runtime.sleep(std::time::Duration::from_millis(1)).await;
            }
        }
        let (mut unread, mut fds) = (vec![], vec![]);
        reader.take_unread(&mut unread, &mut fds);
        assert_eq!(unread, &msg.data()[..10]);

        (&peer).write_all(&msg.data()[..]).unwrap();
        let received = reader.receive_message(1, &mut vec![], &mut vec![]).await;

        assert_eq!(&received.unwrap().data()[..], &msg.data()[..]);
    });
}

/// A message that is whole but can't be taken, as its header counts more file descriptors than
/// came in, or as it is invalid, is an error that leaves it in the reader, with the descriptors
/// that wait, whether it is in the buffer or in an allocation of its own.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn a_message_that_is_an_error_stays_in_the_reader() {
    let (read_end, _write_end) = std::io::pipe().unwrap();
    // A short message and a long one, each of which counts two descriptors.
    let msgs = [100, 64 * 1024].map(|len| {
        let fd = || Fd::from(read_end.as_fd());
        let msg = Message::method_call("/", "Test")
            .build(&(vec![0u8; len], fd(), fd()))
            .unwrap();

        msg.data().to_vec()
    });

    under_every_runtime(|runtime| {
        let (msgs, read_end) = (&msgs, &read_end);

        async move {
            for msg in msgs {
                // A protocol version that doesn't exist makes the message invalid.
                let mut invalid = msg.clone();
                invalid[3] = 2;
                for bytes in [msg, &invalid] {
                    // One of the two descriptors comes in.
                    let fds = vec![read_end.try_clone().unwrap().into()];
                    let script = VecDeque::from([(bytes.clone(), fds)]);
                    let (mut reader, _peer) = scripted(&runtime, Scripted(Mutex::new(script)));

                    let received = reader.receive_message(0, &mut vec![], &mut vec![]).await;

                    match received.unwrap_err() {
                        crate::Error::MissingParameter(_) if bytes == msg => (),
                        crate::Error::InvalidField if bytes != msg => (),
                        e => panic!("{e:?}"),
                    }
                    let (mut unread, mut fds) = (vec![], vec![]);
                    reader.take_unread(&mut unread, &mut fds);
                    assert_eq!(&unread, bytes);
                    assert_eq!(fds.len(), 1, "the descriptor was taken");
                }
            }
        }
    });
}

/// A reader that takes over many long messages, as a connection that was handed over with a
/// backlog leaves unread, grows its buffer to hold them all, and gives that room back once it took
/// them out, whether the last of them is whole, or comes in part and moves into an allocation of
/// its own: the read after the messages has no more room than that of a reader that took nothing
/// over.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[test]
#[timeout(15000)]
fn a_reader_gives_back_the_room_of_the_messages_that_it_took_over() {
    let long = |n: u8| {
        Message::method_call("/", "Test")
            .build(&vec![n; 256 * 1024])
            .unwrap()
    };
    let msgs = [long(1), long(2), long(3), long(4)];
    let short = Message::method_call("/", "Test").build(&()).unwrap();
    let last = msgs[3].data().len();

    under_every_runtime(|runtime| {
        let (msgs, short) = (&msgs, &short);

        async move {
            let buffer = room_of_a_fresh_reader(&runtime, short).await;

            // However much of the last message was taken over.
            for taken_over in [last, 32 * 1024] {
                let rest = &msgs[3].data()[taken_over..];
                let mut script = VecDeque::from([(short.data().to_vec(), vec![])]);
                if !rest.is_empty() {
                    script.push_front((rest.to_vec(), vec![]));
                }
                let rooms = Arc::new(Mutex::new(vec![]));
                let ops = Rooms(Scripted(Mutex::new(script)), rooms.clone());
                let (mut reader, _peer) = scripted(&runtime, ops);
                let mut unread: Vec<u8> = msgs.iter().flat_map(|msg| msg.data().to_vec()).collect();
                unread.truncate(unread.len() - rest.len());
                for (seq, sent) in msgs.iter().chain([short]).enumerate() {
                    let received = reader
                        .receive_message(seq as u64, &mut unread, &mut vec![])
                        .await
                        .unwrap();
                    assert_eq!(&received.data()[..], &sent.data()[..]);
                }

                // The rest of the last message, if any, is read into an allocation of its own.
                let mut reads = vec![];
                if !rest.is_empty() {
                    reads.push(rest.len());
                }
                reads.push(buffer);
                assert_eq!(*rooms.lock().unwrap(), reads, "taken over: {taken_over}");
            }
        }
    });
}

/// The room of the read of a reader that took nothing over, and reads `msg`.
#[cfg(all(target_os = "linux", feature = "handover"))]
async fn room_of_a_fresh_reader(runtime: &Runtime, msg: &Message) -> usize {
    let rooms = Arc::new(Mutex::new(vec![]));
    let script = VecDeque::from([(msg.data().to_vec(), vec![])]);
    let ops = Rooms(Scripted(Mutex::new(script)), rooms.clone());
    let (mut fresh, _peer) = scripted(runtime, ops);
    fresh
        .receive_message(0, &mut vec![], &mut vec![])
        .await
        .unwrap();

    rooms.lock().unwrap()[0]
}

/// Polls `call` until it waits with `stalled` set, that is for a read that found that the peer
/// sends nothing more, and drops it there.
///
/// A runtime that waits for the socket to be readable before each read can have a call wait before
/// it gets to that read, so a call that waits may not be done with the script yet.
#[cfg(all(target_os = "linux", feature = "handover"))]
async fn drop_once_stalled<F>(mut call: F, stalled: &AtomicBool)
where
    F: Future<Output = crate::Result<Message>> + Unpin,
{
    std::future::poll_fn(|cx| match Pin::new(&mut call).poll(cx) {
        Poll::Ready(received) => panic!("a call returned with no message whole: {received:?}"),
        Poll::Pending if stalled.load(Ordering::Relaxed) => Poll::Ready(()),
        Poll::Pending => Poll::Pending,
    })
    .await
}

/// A reader through `ops` over one end of a new socket pair, as a connection holds it, and the
/// other end.
///
/// The other end has written a byte, which the reads of `ops` leave alone, so the socket stays
/// readable for any runtime that waits for it to be before each read.
#[cfg(unix)]
fn scripted<O>(runtime: &Runtime, ops: O) -> (Box<dyn ReadHalf>, UnixStream)
where
    O: SocketOps,
{
    let (left, mut right) = UnixStream::pair().unwrap();
    right.write_all(b"!").unwrap();

    (Box::new(Reader::new(half(runtime, left, ops))), right)
}

/// The operations of a [`Scripted`] socket whose peer sends nothing more once the script is out,
/// rather than closing its end, so that a read then waits. The flag is set once a read finds that.
#[cfg(all(target_os = "linux", feature = "handover"))]
#[derive(Debug)]
struct Stalling(Scripted, Arc<AtomicBool>);

#[cfg(all(target_os = "linux", feature = "handover"))]
impl SocketOps for Stalling {
    fn recv(&self, source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        if self.0.0.lock().unwrap().is_empty() {
            self.1.store(true, Ordering::Relaxed);

            return Err(std::io::ErrorKind::WouldBlock.into());
        }

        self.0.recv(source, buffer)
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        self.0.send(source, buffers, fds)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// The operations of a [`Scripted`] socket that note how much room each read is given.
#[cfg(unix)]
#[derive(Debug)]
struct Rooms(Scripted, Arc<Mutex<Vec<usize>>>);

#[cfg(unix)]
impl SocketOps for Rooms {
    fn recv(&self, source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        self.1.lock().unwrap().push(buffer.len());

        self.0.recv(source, buffer)
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        self.0.send(source, buffers, fds)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// Asserts that `source` is in non-blocking mode.
///
/// A read on a socket with nothing to read is how it shows: a socket that blocks would wait for
/// something that never comes, and the test's timeout is what ends it.
fn assert_non_blocking(source: &IoSource) {
    let error = read(source, &mut [0; 1]).unwrap_err();

    assert_eq!(
        error.kind(),
        std::io::ErrorKind::WouldBlock,
        "the connected socket is not in non-blocking mode",
    );
}

/// Reads what the socket of `source` holds into `buffer`, as std's TCP stream, which reads a socket
/// of any kind.
pub(crate) fn read(source: &IoSource, buffer: &mut [u8]) -> std::io::Result<usize> {
    super::with_std(source, |mut stream: &TcpStream| stream.read(buffer))
}

/// The address that the TCP stream of `source` is bound to.
pub(crate) fn local_addr(source: &IoSource) -> SocketAddr {
    super::with_std(source, |stream: &TcpStream| stream.local_addr()).unwrap()
}

/// The address of the peer of the unix-domain stream of `source`.
#[cfg(any(target_os = "android", target_os = "linux"))]
pub(crate) fn peer_addr(source: &IoSource) -> std::io::Result<std::os::unix::net::SocketAddr> {
    super::with_std(source, |stream: &UnixStream| stream.peer_addr())
}

/// A unix-domain listener bound to `path`, with room in its backlog for one connection.
///
/// std listens with a backlog of its own, and listening again sets it anew. On Linux and Android, a
/// backlog of zero has room for one connection, and a connect waits for room once that is taken.
#[cfg(any(target_os = "android", target_os = "linux"))]
pub(crate) fn listener_with_room_for_one(
    path: &std::path::Path,
) -> std::os::unix::net::UnixListener {
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    // SAFETY: `listener` keeps its descriptor open for as long as the call lasts.
    let ret = unsafe { libc::listen(listener.as_raw_fd(), 0) };
    assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());

    listener
}

/// A loopback TCP port that refuses every connection made to it.
///
/// Only a port nothing listens on can refuse a connection, and a test needs one that no other
/// test can be handed while it runs. A socket that is bound and never listened on is both: the
/// kernel answers a connection to it with a reset, and the port is this value's until it is
/// dropped.
pub(crate) struct RefusedPort {
    // Holding the bound sockets is what holds the port; nothing else is ever done with them.
    _bound: Vec<TcpSocket>,
    addresses: Vec<SocketAddr>,
}

impl RefusedPort {
    /// A refused port on the loopback address of one family.
    pub(crate) fn on(loopback: IpAddr) -> Self {
        Self::reserve(&[loopback])
    }

    /// A refused port on every address `host` resolves to.
    ///
    /// A name can stand for an address of either family, and a connection to it tries every
    /// address the resolver hands back, so all of them have to refuse it.
    pub(crate) fn for_host(host: &str) -> Self {
        let resolved = (host, 0)
            .to_socket_addrs()
            .unwrap_or_else(|e| panic!("`{host}` resolves to nothing: {e}"));
        let mut addresses = Vec::new();
        for address in resolved {
            if !addresses.contains(&address.ip()) {
                addresses.push(address.ip());
            }
        }

        Self::reserve(&addresses)
    }

    /// The address a connection is refused at, in the family reserved first.
    pub(crate) fn address(&self) -> SocketAddr {
        self.addresses[0]
    }

    /// The port, which is the same number in every family it was reserved in.
    pub(crate) fn port(&self) -> u16 {
        self.address().port()
    }

    /// One port, held in the family of every address in `addresses`.
    fn reserve(addresses: &[IpAddr]) -> Self {
        for _ in 0..PORT_ATTEMPTS {
            if let Some(reserved) = Self::attempt(addresses) {
                return reserved;
            }
        }

        panic!("no ephemeral port was free in every family of {addresses:?}");
    }

    /// One try at holding the same port in the family of every address in `addresses`.
    ///
    /// The kernel picks the number for the first address and the rest ask for that same one, so a
    /// number already taken in one of their families gives up on the try rather than on the whole
    /// reservation: another number may well be free in all of them.
    fn attempt(addresses: &[IpAddr]) -> Option<Self> {
        let (first, rest) = addresses
            .split_first()
            .expect("a port is reserved on at least one address");
        let first = SocketAddr::new(*first, 0);
        let first = bound(first)
            .unwrap_or_else(|e| panic!("cannot bind an ephemeral port on {first}: {e}"));
        let port = first
            .local_addr()
            .expect("a bound socket reports the address it was given")
            .port();

        let mut sockets = vec![first];
        for address in rest {
            let address = SocketAddr::new(*address, port);
            match bound(address) {
                Ok(socket) => sockets.push(socket),
                // This family has the number taken, and another number may be free in all of
                // them; anything else is not about the number at all.
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return None,
                Err(e) => panic!("`{address}` cannot be reserved: {e}"),
            }
        }

        Some(Self {
            addresses: addresses
                .iter()
                .map(|address| SocketAddr::new(*address, port))
                .collect(),
            _bound: sockets,
        })
    }
}

/// How many ports a reservation tries before it gives up.
///
/// Every try needs one number that is free in the family of each address involved, which a port
/// taken in one of them can deny; a second number is already unlikely to be needed.
const PORT_ATTEMPTS: usize = 8;

/// A TCP socket bound to `address` and listened on by nobody.
///
/// std binds a TCP socket only to listen on it, and Tokio's socket binds one without listening. It
/// makes the socket and binds it with a call each, and needs no runtime for either.
fn bound(address: SocketAddr) -> std::io::Result<TcpSocket> {
    let socket = match address {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }?;

    socket.bind(address).map(|()| socket)
}

/// `stream`, registered on `runtime` as one half of a socket with `ops`.
#[cfg(unix)]
fn half<S, O>(runtime: &Runtime, stream: S, ops: O) -> Arc<RegisteredIo<O>>
where
    S: Into<OwnedFd>,
    O: SocketOps,
{
    Arc::new(super::registered(runtime, stream, ops).unwrap())
}

/// The operations of a unix socket, which note the messages and descriptors of each write.
///
/// A message is a buffer of a write of its own, so the buffers are the messages.
#[cfg(unix)]
#[derive(Debug, Default)]
pub(crate) struct Recording {
    /// How many buffers, and so messages, and how many descriptors each write took, in order.
    pub(crate) writes: Arc<Mutex<Vec<(usize, usize)>>>,
}

#[cfg(unix)]
impl SocketOps for Recording {
    fn recv(&self, source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        UnixOps.recv(source, buffer)
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        let written = UnixOps.send(source, buffers, fds)?;
        self.writes.lock().unwrap().push((buffers.len(), fds.len()));

        Ok(written)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// The operations of a unix socket, which count the reads that bring anything and limit each to
/// the next of a cycle of sizes.
#[cfg(unix)]
#[derive(Debug)]
struct Trickle {
    sizes: &'static [usize],
    reads: Arc<Mutex<usize>>,
}

#[cfg(unix)]
impl Trickle {
    /// Reads that are limited to each of `sizes` in turn.
    fn with_sizes(sizes: &'static [usize]) -> Self {
        Self {
            sizes,
            reads: Arc::default(),
        }
    }
}

#[cfg(unix)]
impl Default for Trickle {
    /// Reads that are limited to nothing but the room they are given.
    fn default() -> Self {
        Self::with_sizes(&[usize::MAX])
    }
}

#[cfg(unix)]
impl SocketOps for Trickle {
    fn recv(&self, source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        let mut reads = self.reads.lock().unwrap();
        let len = buffer.len().min(self.sizes[*reads % self.sizes.len()]);
        let received = UnixOps.recv(source, &mut buffer[..len])?;
        *reads += 1;

        Ok(received)
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        UnixOps.send(source, buffers, fds)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// The operations of a unix socket that hand out the reads of a script, as the kernel could have
/// split the writes of the peer into them, rather than reading the socket.
///
/// A read that has less room than the next one of the script takes in what it has room for, and
/// leaves the rest for the next, which no descriptors come with: the kernel hands them over with
/// the first read that takes in any of the bytes that they came with.
#[cfg(unix)]
#[derive(Debug)]
struct Scripted(Mutex<VecDeque<(Vec<u8>, Vec<OwnedFd>)>>);

#[cfg(unix)]
impl SocketOps for Scripted {
    fn recv(&self, _source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        let mut reads = self.0.lock().unwrap();
        let Some((bytes, fds)) = reads.pop_front() else {
            return Ok(Recv::bytes(0));
        };
        let len = bytes.len().min(buffer.len());
        buffer[..len].copy_from_slice(&bytes[..len]);
        if len < bytes.len() {
            reads.push_front((bytes[len..].to_vec(), vec![]));
        }

        Ok(Recv {
            len,
            fds,
            control_truncated: false,
        })
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        UnixOps.send(source, buffers, fds)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// The operations of a [`Scripted`] socket whose first read is cut off in what came along with its
/// bytes, as the kernel cuts off a read whose file descriptors it drops: the descriptors of that
/// read of the script stand for the first of those that came.
#[cfg(unix)]
#[derive(Debug)]
struct CutOff(Scripted, AtomicBool);

#[cfg(unix)]
impl CutOff {
    /// The reads of `script`, the first of them cut off.
    fn new(script: VecDeque<(Vec<u8>, Vec<OwnedFd>)>) -> Self {
        Self(Scripted(Mutex::new(script)), AtomicBool::new(false))
    }
}

#[cfg(unix)]
impl SocketOps for CutOff {
    fn recv(&self, source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        let mut recv = self.0.recv(source, buffer)?;
        recv.control_truncated = !self.1.swap(true, Ordering::Relaxed);

        Ok(recv)
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        self.0.send(source, buffers, fds)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// The operations of a unix socket whose first read that brings file descriptors drops the last of
/// them, and is cut off in what came along with its bytes, as the kernel cuts off a read that
/// brings more descriptors than the process has room for.
#[cfg(all(unix, feature = "p2p"))]
#[derive(Debug, Default)]
pub(crate) struct DropsOne(AtomicBool);

#[cfg(all(unix, feature = "p2p"))]
impl SocketOps for DropsOne {
    fn recv(&self, source: &IoSource, buffer: &mut [u8]) -> std::io::Result<Recv> {
        let mut recv = UnixOps.recv(source, buffer)?;
        if !recv.fds.is_empty() && !self.0.swap(true, Ordering::Relaxed) {
            let _ = recv.fds.pop();
            recv.control_truncated = true;
        }

        Ok(recv)
    }

    fn send(
        &self,
        source: &IoSource,
        buffers: &[IoSlice<'_>],
        fds: &[BorrowedFd<'_>],
    ) -> std::io::Result<usize> {
        UnixOps.send(source, buffers, fds)
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }
}

/// Asserts that `error` is that of a message whose file descriptors the kernel dropped, or of a
/// hand-over of a connection over a socket that it dropped some of.
#[cfg(unix)]
pub(crate) fn assert_fds_dropped(error: &crate::Error) {
    let crate::Error::InputOutput(e) = error else {
        panic!("{error:?}");
    };
    assert_eq!(e.to_string(), fds_dropped_error().to_string(), "{error:?}");
}

/// Polls `sending` until it wrote part of its message to the socket of `peer`, which doesn't
/// read, and waits for room for the rest.
#[cfg(all(unix, feature = "p2p"))]
pub(crate) async fn stuck<F>(
    runtime: &Runtime,
    mut sending: std::pin::Pin<&mut F>,
    peer: &UnixStream,
) where
    F: Future<Output = crate::Result<()>>,
{
    while unread_len(peer) == 0 {
        let sent = futures_lite::future::poll_once(sending.as_mut()).await;
        assert!(
            sent.is_none(),
            "the socket took the whole message: {sent:?}"
        );
        // For the runtime to see the socket writable, if it waits for that first.
        runtime.sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// How many bytes are in `socket`, yet to be read: what a peer that doesn't read was sent, or what
/// a connection has yet to read of what its peer sent.
#[cfg(all(
    unix,
    any(feature = "p2p", all(target_os = "linux", feature = "handover"))
))]
pub(crate) fn unread_len(socket: impl AsFd) -> usize {
    let mut unread: libc::c_int = 0;
    // SAFETY: `unread` is the `int` that the call writes, and `socket` stays open for as long as
    // the call lasts.
    let ret = unsafe { libc::ioctl(socket.as_fd().as_raw_fd(), libc::FIONREAD, &raw mut unread) };
    assert!(ret >= 0, "{}", std::io::Error::last_os_error());

    usize::try_from(unread).unwrap()
}

/// Sets the size of the send buffer of `socket` to `size` bytes, as the kernel rounds it.
#[cfg(unix)]
fn set_send_buffer_size(socket: &impl AsFd, size: libc::c_int) {
    // SAFETY: The value is the `int` whose size the call is given, and `socket` stays open for as
    // long as the call lasts.
    let ret = unsafe {
        libc::setsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            std::mem::size_of_val(&size) as libc::socklen_t,
        )
    };
    assert_eq!(ret, 0, "{}", std::io::Error::last_os_error());
}

/// The read end of a pipe that holds `contents`, and nothing after them.
#[cfg(unix)]
fn pipe_with(contents: &str) -> OwnedFd {
    let (read_end, mut write_end) = std::io::pipe().unwrap();
    write_end.write_all(contents.as_bytes()).unwrap();

    read_end.into()
}

/// The inode of the file that `fd` is open on.
#[cfg(unix)]
fn inode(fd: &impl AsFd) -> u64 {
    use std::os::unix::fs::MetadataExt;

    std::fs::File::from(fd.as_fd().try_clone_to_owned().unwrap())
        .metadata()
        .unwrap()
        .ino()
}

/// Everything there is to read from the pipe whose read end is `fd`.
#[cfg(unix)]
fn read_from(fd: BorrowedFd<'_>) -> String {
    let mut contents = String::new();
    std::fs::File::from(fd.try_clone_to_owned().unwrap())
        .read_to_string(&mut contents)
        .unwrap();

    contents
}

/// A runtime whose registrations keep no source of their own.
///
/// That is what lets a test see when the source a [`RegisteredIo`] holds is released: the peer of
/// the socket pair only reads end-of-file once the last owner of the descriptor has let go.
#[cfg(unix)]
#[derive(Clone, Debug)]
struct Watching {
    inner: TestRuntime,
    peer: Arc<UnixStream>,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[cfg(unix)]
impl crate::runtime::traits::Runtime for Watching {
    type RegisteredIoSource = WatchingRegistration;
    type Sleep = <TestRuntime as crate::runtime::traits::Runtime>::Sleep;
    type Task<T>
        = <TestRuntime as crate::runtime::traits::Runtime>::Task<T>
    where
        T: Send + 'static;

    fn register_io_source(&self, source: IoSource) -> std::io::Result<WatchingRegistration> {
        drop(source);

        Ok(WatchingRegistration {
            peer: self.peer.clone(),
            log: self.log.clone(),
        })
    }

    fn sleep(&self, duration: std::time::Duration) -> Self::Sleep {
        crate::runtime::traits::Runtime::sleep(&self.inner, duration)
    }

    fn spawn<T>(
        &self,
        name: &str,
        future: impl Future<Output = T> + Send + 'static,
    ) -> Self::Task<T>
    where
        T: Send + 'static,
    {
        crate::runtime::traits::Runtime::spawn(&self.inner, name, future)
    }

    fn connect_tcp(
        &self,
        address: SocketAddr,
    ) -> impl Future<Output = std::io::Result<IoSource>> + Send {
        crate::runtime::traits::Runtime::connect_tcp(&self.inner, address)
    }

    fn connect_unix(
        &self,
        path: &std::path::Path,
    ) -> impl Future<Output = std::io::Result<IoSource>> + Send {
        crate::runtime::traits::Runtime::connect_unix(&self.inner, path)
    }

    fn spawn_process(
        &self,
        command: std::process::Command,
        stdin: std::process::Stdio,
        stdout: std::process::Stdio,
        stderr: std::process::Stdio,
    ) -> std::io::Result<
        crate::runtime::erased::BoxFuture<'static, std::io::Result<std::process::ExitStatus>>,
    > {
        crate::runtime::traits::Runtime::spawn_process(&self.inner, command, stdin, stdout, stderr)
    }
}

/// A registration that records, as it goes, whether the source it was given is still open.
#[cfg(unix)]
#[derive(Debug)]
struct WatchingRegistration {
    peer: Arc<UnixStream>,
    log: Arc<Mutex<Vec<&'static str>>>,
}

#[cfg(unix)]
impl crate::runtime::traits::PollIo for WatchingRegistration {
    fn poll_io<T>(
        &self,
        _cx: &mut std::task::Context<'_>,
        _interest: crate::runtime::Interest,
        mut operation: impl FnMut() -> std::io::Result<T>,
    ) -> std::task::Poll<std::io::Result<T>> {
        std::task::Poll::Ready(operation())
    }
}

#[cfg(unix)]
impl Drop for WatchingRegistration {
    fn drop(&mut self) {
        // A closed source makes the peer of the socket pair read end-of-file; while it is open
        // the non-blocking read finds nothing to return instead.
        let closed = matches!((&*self.peer).read(&mut [0; 1]), Ok(0));

        self.log.lock().unwrap().push(if closed {
            "the source is closed"
        } else {
            "the source is still open"
        });
    }
}

/// The credentials of the peer of a unix socket come from the socket alone, so the runtime is
/// handed no blocking work for them.
///
/// The peer of a socket pair is this process itself, so what the lookup finds is of no interest
/// here; what is, is whether the runtime was handed any blocking work to find it.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn the_credentials_of_a_unix_peer_hand_the_runtime_no_work() {
    let counting = TestRuntime::new();
    let (left, _peer) = UnixStream::pair().unwrap();
    let mut socket = Reader::new(half(
        &Runtime::from_external(counting.clone()),
        left,
        UnixOps,
    ));

    futures_lite::future::block_on(ReadHalf::peer_credentials(&mut socket)).unwrap();

    assert_eq!(counting.blocking_calls(), 0);
}
