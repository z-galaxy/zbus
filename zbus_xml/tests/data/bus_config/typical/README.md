# Typical configuration files

Configuration files of the system bus and the session bus as a system has them, written for busd's
tests and benchmarks, from which they come: `session.conf` and `system.conf`, which configure the
buses, `system-local.conf`, what an administrator changes of the system bus, and the policies that
the services of the system install in `system.d`. The services, their names and their members are
made up, but the files are written as those of a real system are, with what they have in common:
XML declarations, document type declarations, comments, attributes over several lines, indentation
of spaces or of tabs, and policies of each kind, of a few rules each, and one,
`org.example.Tasks1.conf`, of over a hundred, as the largest services have.

`system.conf` includes `system.d`, beside it, and files of `/etc/dbus-1` too, which the tests leave
alone: `BusConfig` reads one file and follows no includes, so the tests parse each file on its own.
