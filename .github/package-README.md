# Wiredata

Extract the whole archive into a writable folder. Windows programs have an
`.exe` suffix. On Linux, keep the executable permissions from the archive.
A serial port requires permission to access the device. On Linux the GUIs also need
`zenity`, which shows their questions.

## First run

Open `listener-gui` to configure receivers, `talker-gui` to edit senders or
`linemon` to watch one serial or UDP port. For command-line options run
`./listener --help` and `./talker --help` from the extracted folder.

To try a local UDP connection, copy the [Talker example](profiles/profile.example.toml)
to `local.toml` in this folder. Under `[channels.interface.mode]`, change
`type` to `"unicast"` and `destination` to `"127.0.0.1:18180"`.
The original example uses broadcast. Check the destination before sending.

1. In Listener, add a UDP channel bound to 127.0.0.1 on port 18180 and start it.
2. From this folder run `./talker --profile-path local.toml`.
3. Check that the incoming byte count rises. Press Ctrl-C to stop Talker and
   stop the Listener channel.

On Windows, stop a command-line program with Ctrl-C or Ctrl-Break to get its
summary and exit code. If you close its console window instead, Windows ends the
program and the exit code is 0xC000013A.

There is a one-page guide online for each program:
[Linemon](https://github.com/BillFanning/wiredata/blob/master/docs/linemon.md),
[Listener](https://github.com/BillFanning/wiredata/blob/master/docs/listener.md) and
[Talker](https://github.com/BillFanning/wiredata/blob/master/docs/talker.md). See the [MIT](LICENSE-MIT) and [Apache](LICENSE-APACHE)
license files included here.
