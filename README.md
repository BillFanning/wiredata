# wiredata

Tools for testing and logging devices that listen and talk over **serial ports** and **UDP**.

```mermaid
flowchart LR
    T["<b>Talker</b><br/>sends test data"] -->|serial or UDP| D["Your devices<br/>or programs"]
    D -->|serial or UDP| K["<b>Linemon</b><br/>a quick look at one port"]
    D -->|serial or UDP| L["<b>Listener</b><br/>watches and records many ports"]
    L --> F[("Recordings")]
```

## Which one do I need?

| I want to… | Use |
|---|---|
| See what is coming out of one port, right now | [Linemon](docs/linemon.md) |
| Watch many ports at once, record them, and leave it running for weeks | [Listener](docs/listener.md) |
| Send messages to a device right now or for weeks on a schedule | [Talker](docs/talker.md) |

## The five programs

| Program | What it is | Good for |
|---|---|---|
| `linemon` | Linemon (GUI) | Quick and easy troubleshooting of one stream |
| `listener-gui` | Listener (GUI) | Setting up channels and watching them |
| `listener` | Listener, on the command line | Unattended logging, services and scripts |
| `talker-gui` | Talker (GUI) | Building messages and watching them go out |
| `talker` | Talker, on the command line | Repeatable tests and scripts |

- The GUI and command-line versions share **profiles**: set them up in the
  GUI, then run the same file from the command line.
- What arrives is shown and recorded **as it arrived**, never split up or
  interpreted.
- Linemon and Listener never send data. Talker never shows what comes back.

## Get it

1. Download the file for your system from the
   [Releases page](https://github.com/BillFanning/wiredata/releases/latest):
   - **Windows 10 or 11, 64-bit:** `wiredata-<version>-windows-x86_64.zip`
   - **Linux, 64-bit Intel or AMD, glibc 2.35 or newer:**
     `wiredata-<version>-linux-x86_64.tar.gz`
2. Extract it anywhere. There is nothing to install.
3. Run a program.

- **Windows** may show "Windows protected your PC", because the programs are not
  code-signed yet. Click **More info**, then **Run anyway**.
- **Linux** needs permission to use serial ports:
  `sudo usermod -aG dialout $USER`, then log out and back in. The GUIs also need
  `zenity`, which shows their questions: `sudo apt install zenity`.
  On a minimal system or WSL, also run
  `sudo apt install libxkbcommon-x11-0 adwaita-icon-theme-full`. Without them the
  GUIs may not open, or the mouse pointer may be invisible.

## Try it without a device

1. Open `linemon`, choose UDP, set the port to 18180 and press **Start**.
2. Open `talker-gui` and add a UDP channel that sends Unicast to `127.0.0.1`,
   port 18180.
3. Click **+ Add Message**, type a message, set its interval to 20 ms and press
   **Start channel**. It appears in Linemon 50 times a second.

## Running unattended

Save a profile in the GUI, then run it from the command line:

```sh
listener --profile site.toml
talker --profile-path test.toml --quiet --log-file
```

Both programs keep retrying a port that is missing or fails, print a summary when
they stop, and shut down cleanly on Ctrl-C or when the system asks. To run
Listener as a service, see the [deployment guide](deploy/README.md).

**`listener` options**

| Option | What it does |
|---|---|
| `--profile <PATH>` | Run a saved profile: every channel, recording and trigger in it |
| `--udp <PORT>` | Quick start: receive on one UDP port |
| `--serial <PORT>` | Quick start: receive from one serial port |
| `--baud <BAUD>` | Baud rate for `--serial` (9600 if left out) |
| `--require-all` | Stop unless every channel starts |
| `-g`, `--gui` | Open the GUI |
| `--cli` | Stay on the command line even when no source is given |

**`talker` options**

| Option | What it does |
|---|---|
| `-P`, `--profile-path <FILE>` | Run a profile from any file |
| `-p`, `--profile <NAME>` | Run a profile by name from the profile folder |
| `--profile-dir <DIR>` | Use a different profile folder |
| `-l`, `--list-profiles` | List the profiles in the folder |
| `-e`, `--echo` | Print each message as it is sent |
| `--echo-format <FORMAT>` | Print it as `rendered`, `raw` or `hex` |
| `--no-tag` | Leave the channel number off printed messages |
| `-L`, `--log-file [<PATH>]` | Also write the log to a file |
| `-q`, `--quiet` | Keep the log off the screen |
| `--require-all` | Stop unless every channel opens |
| `-g`, `--gui` | Open the GUI |

Both also take `--help` and `--version`.

**Exit codes**, the same for both, so a script can tell how a run went:

| Code | Meaning |
|---|---|
| 0 | Healthy, or every outage recovered |
| 1 | Internal error |
| 2 | Bad options or profile, nothing could start, or `--require-all` failed |
| 3 | Something never started or was down at the end |
| 4 | Did not finish shutting down cleanly in time |

On Windows, stop a program with Ctrl-C to get its code. Closing its console window
ends it with 0xC000013A instead.

## More

- **Building and contributing:** [DEVELOPMENT.md](DEVELOPMENT.md) and
  [AGENTS.md](AGENTS.md)
- **Every detail:** specifications for [Talker](talker/docs/talker_specification.md),
  [Listener and Linemon](listener/docs/listener_specification.md), and the
  [NMEA 0183 library](nmea0183/docs/nmea0183_specification.md)
- **License:** [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), whichever you prefer
