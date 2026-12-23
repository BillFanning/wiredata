# Listener Specification v2.7.18

Status: Draft (stream-only architecture; the Message infrastructure is removed)
Audience: human reviewers, Rust implementers, and code-generation agents
Primary implementation language: Rust
Primary editor workflow: VS Code + rust-analyzer

Revision note (2026-12-22) — recordings that go on, and stops that finish:

- **§55, §59 One recording from Start to Start.** The overwrite policy applies
  once after a user's Start. A later Begin and an automatic reconnect continue
  the same recording, in the same folder. Before this, a reconnect under
  Overwrite replaced what had been recorded (ADR-117, ADR-121).
- **§59 File names.** Hourly files are named `_hHH`, and a day's further files
  `_partNNNN`. A file from an older version never stops a recording
  (ADR-117, ADR-122).
- **§59, §70 Recording folders.** The marker identifies the folder, and
  recovery, a reconnect and Resume accept only that folder (ADR-117).
- **§55, §56.1, §57, §121 Failed writes and overwrites.** After a failed write
  the data and its index are cut back together. An overwrite keeps the old
  files until the new ones are ready. Each file in use has a lock (ADR-114).
- **§3.1 Stops.** SIGHUP is a graceful stop. A repeated Ctrl-C cannot end a
  stop early, and the exit code Windows gives when it ends the process is
  described (ADR-119, ADR-123).
- **§50.2, §50.3, §70, §91.2 Smaller changes.** Idle timing and markers, unconfirmed
  RTS and DTR levels, Linemon port changes, overlapping profile operations and
  the final count of dropped datagrams (ADR-115, ADR-119, ADR-120).

Where a requirement leads the implementation, [TODO.md](TODO.md) lists what is
not yet built.

Earlier revisions are in [REVISIONS.md](REVISIONS.md). They live there rather
than here for two reasons: a document's version number belongs only in its own
header (AGENTS.md §2), and a reader opening a specification should reach §1
without first crossing every change it has ever had.

---

## 0. Purpose of This Document

This document defines the functional requirements, architecture, runtime model, and recommended Rust implementation structure for `Listener`.

`Listener` is a cross-platform utility for receiving byte-oriented data from serial and network sources, displaying that verbatim byte stream in multiple representations, and optionally recording it to files.

This document is intended to be placed at:

```text
listener/docs/listener_specification.md
```

Codex and other code-generation tools should treat this specification as authoritative unless the user explicitly revises it.

---

# Part I — Product Definition

## 1. Product Overview

`Listener` is a streamed communication data acquisition, inspection, display, and recording application. It treats every source as a verbatim byte stream — it does not parse, frame, or decode that stream into messages.

Primary use cases:

- Inspect data arriving from serial ports.
- Inspect UDP unicast, broadcast, and multicast data.
- Log several Channels unattended for weeks, from the CLI or the GUI.
- Display the received byte stream in Raw, Rendered, and Hex views.
- Find and highlight byte patterns in the stream, and trigger actions on them.
- Record the original received bytes or the rendered display output.

`Listener` is a passive receive-side tool. It observes, displays, and records. It is not a packet injection tool, control system, SCADA system, or hard real-time system.

## 2. Supported Platforms

Listener shall run natively on:

- Windows
- Linux
- macOS

Platform-specific behavior shall be isolated to transport, file-system, and UI integration layers where practical.

## 3. Interfaces

Listener shall eventually support:

- CLI operation
- GUI operation

Both interfaces shall be thin presentation layers over shared core/runtime logic.

The UI shall not own transport handles, recording handles, or channel pipeline state.

### 3.1 Unattended CLI Operation

The CLI follows the workspace CLI contract (talker ADR-060) as adopted by
ADR-046:

- **Start what can start.** A Channel that fails at start is retried under its
  `ReconnectPolicy` (§9.1) while the others run. A Channel with reconnect off
  stays down. `--require-all` instead stops everything and exits when any
  Channel fails to start.
- **Warn loudly.** A WARNING banner on stderr, not hidden by `--quiet`, names each
  Channel that did not start and why. A reminder repeats every 5 minutes while a
  Channel is down, a line reports each recovery, and a final summary names every
  Channel's outcome, every recording gap (§56.1), the datagrams the operating
  system dropped (§101), and how many times each Match Rule fired.
- **No line for each rule firing** (ADR-108). A rule can fire many times a
  second, so the CLI prints nothing when one fires. A Notify rule's line
  reaches the console and the event log at most once every 5 minutes (§50.2),
  and the summary gives every rule's total.
- **At start,** a warning names each recording Channel that has reconnect off.
- **A profile Channel that fails its check counts** (ADR-088). It gets a
  WARNING, a "never started" summary line and makes the run degraded (exit 3);
  with `--require-all` the run does not start (exit 2).
- **A profile Channel that can never start is not loaded** (ADR-112), and
  counts as one that fails its check does. That is a UDP port of 0, which
  means no port has been chosen; no serial port; a baud rate of 0; and Mark
  or Space parity or 1.5 stop bits, which no port opens with (§14.1). The
  GUI keeps such a Channel for editing and does not start it.
- **Flags that would be ignored are refused** (exit 2): a second source
  (`--profile`, `--udp`, `--serial`), a source with `--gui`, `--baud` without
  `--serial`, `--udp 0` and `--baud 0`.
- **Channels are named by name,** never by UUID.
- **Console output never holds up reception** (ADR-055). Every line printed
  while Channels run, log lines included, goes through a bounded queue. When
  the console does not take output, lines beyond the queue are dropped and
  counted, and the closing lines say how many. The final summary is printed
  after the Channels have stopped and is never dropped. The event log (§118)
  is the record.
- **Output that goes away never ends a run** (ADR-106). When writing to
  standard output or standard error fails, such as on a pipe whose reader has
  ended, the Channels keep running and the event log gets one WARNING per
  stream, naming it and the error. A lost standard output is also said on
  standard error. Listener learns of the loss only when it next writes to that
  stream, and the exit code does not change.
- **Stop signals.** Ctrl-C, SIGTERM and terminal hangup (SIGHUP) on Unix, and
  Ctrl-C, Ctrl-Break, console close, logoff and shutdown on Windows all perform the graceful stop of §113. A stop request is
  acted on even while a port is still opening: the open is left behind, and the
  other Channels stop gracefully (ADR-052). The event log (§118) records which
  request stopped the run.
- **When Windows ends the process** (ADR-123). Closing the console window,
  signing out or shutting down starts the graceful stop, but Windows then ends
  the process itself. The exit code is Windows' own, 0xC000013A (-1073741510),
  whatever the run's outcome was, and Windows may not wait for a slow stop. To
  get the program's exit code and its summary, stop it with Ctrl-C or
  Ctrl-Break. Pressing either again during the stop changes nothing.
- **Transport health at stop** (ADR-119). Use the effective Channel states
  just before shutdown. An unfinished reconnect counts as down. A recovered
  Channel counts as up even if the next periodic check has not run.
- **A recording down at the stop counts** (ADR-107). A recording that was not
  recording when the run stopped, because it was in a gap, faulted while
  stopping or never began, makes the run degraded (exit 3), and its summary
  line says it was not recording at the stop. A gap that closed before the
  stop is listed in the summary and does not change the exit code.
- **Exit codes:**

  | Code | Meaning |
  |---|---|
  | 0 | Healthy, or every outage recovered (recording gaps that closed before the stop do not change this) |
  | 1 | Internal error |
  | 2 | Invalid profile, nothing could start, or `--require-all` failed |
  | 3 | Degraded: a Channel never started, a Channel was down at shutdown, or a recording was not recording at shutdown |
  | 4 | Finalization incomplete at shutdown (§113) |

The CLI does not install itself as a service. `deploy/` at the workspace root
holds example systemd and Task Scheduler definitions.

### 3.2 GUI Presentation

- **Hover text** (ADR-056) — a hover that explains something opens with one
  sentence in bold that states the point, followed by short paragraphs set
  apart by blank lines. It is written in plain, complete sentences, using the
  names on screen, and explains only what the element it belongs to shows. A
  short hint (a button's action, a keyboard shortcut, a path) stays one plain
  line. A separator never reuses `/`, which on these screens means "per".
- **The Receive diagnostics card has no header row** (ADR-057): no title and
  no status badge. Each of its Transport, Pressure and Pipeline rows marks
  itself with ⚠ when it wants attention, and drops and Serial stalls have
  their own callouts. The card sits inside the Diagnostics drop-down, then
  the Last run summary, then the log, and the drop-down's header names any
  row marked ⚠, so a closed drop-down still shows it. The log shows every
  entry, with no filter by severity (ADR-104).
- **A status bar ends the window**, as in Talker: one line with a glyph for
  the state that most wants attention (faulted, then reconnecting, then
  running), every Channel's state in words ("All running", "1/3 running, 1
  faulted" or "Stopped"), the bytes received, the error and warning totals
  of the Channel rows (entries since each Channel last started, §89.1), and
  the profile's path.

---

# Part II — Core Terms and Conceptual Model

## 4. Definitions

### 4.1 Channel

A Channel is a configured source of received data or connection events.

Channel types:

- Serial Channel
- UDP Channel

For user-created Serial and UDP Channels, the `+ Add` template chooses the
transport kind. Configure Interface edits that kind's parameters but does not
replace it with another transport. *Connection* never names the configured
endpoint, which is why the editor is Configure Interface.

TCP Listener and TCP Connection Channels do not exist in this release (ADR-047).
A profile that names one loads without it, and a warning names the Channel (§72).

### 4.2 Byte Stream

A Byte Stream is an ordered sequence of received bytes.

Serial Channels produce Byte Streams.

### 4.3 Stream

The received data is a single verbatim **byte stream** — the bytes as the transport read them, in arrival order. `Listener` does not segment the stream into records. (UDP datagrams arrive with their boundaries preserved, §15, but those boundaries are a reception/recording detail, not a unit the stream is reframed around.)

### 4.4 Message Extraction

_Removed. There is no extraction (§20)._

### 4.5 Decoder

_Removed. There is no decoder (§29)._

### 4.6 Metadata

_Removed. The only reception facts kept are the running byte count (§25) and the per-chunk arrival time (§26); there is no per-Message metadata._

### 4.7 Payload Metadata

_Removed (see §4.6)._

### 4.8 Protocol Metadata

_Removed (see §4.5)._

### 4.9 Integrity Metadata

_Removed (see §4.5)._

### 4.10 Display View

A Display View is a presentation of Channel data.

Each Channel has exactly one Display View, whose modes are switchable (§48).

### 4.11 Recording

Recording is live persistent output written while data is being received.

Recording is distinct from Export.

### 4.12 Export

Export would be an on-demand operation performed on currently retained runtime
information. It is deferred (§60, Appendix A).

### 4.13 Profile

A Profile is a persisted Listener workspace configuration.

Profiles store configuration only.

### 4.14 Runtime Object

A Runtime Object exists only while Listener is running and is not persisted in Profiles.

Examples:

- Display History (stream scrollback)
- Active file handles
- Runtime warnings/errors

---

# Part III — Architectural Principles

## 5. Core Principles

### 5.1 Byte Stream First

Received bytes are the authoritative source. Display, recording, find/triggers, and export are all derived from the verbatim byte stream — nothing reframes or reinterprets it.

### 5.2 No Reframing

The stream is never segmented into messages or records. There is no extraction stage and no message boundary (§17–18).

### 5.3 No Decoding

`Listener` does not interpret protocol meaning. NMEA and any other protocol are carried as ordinary bytes (§29).

### 5.4 Display Is Presentation Only

Display rendering shall not alter:

- Received bytes
- Raw recordings

### 5.5 Recording Fidelity

Raw recording is byte-exact (§53). Display recording reflects exactly what the chosen view renders (§54). Neither alters the received bytes.

### 5.6 Recording Preserves Original Data

Raw Recording is the authoritative persistent representation of the received data
it contains. It is byte-exact and contiguous up to a known end, but is not
guaranteed complete under sustained overload — see fault behavior (§56.1).

Raw Recording shall preserve:

- Original byte values
- Original byte ordering
- Original chunk / datagram ordering

### 5.7 Configuration and Runtime Separation

Profiles store configuration, not runtime state.

### 5.8 Failure Isolation

Subsystem failures shall remain isolated whenever practical.

A Recording failure shall not stop Reception if Reception can safely continue.

### 5.9 Acquisition Priority

Reception is higher priority than display completeness.

When pressure occurs, Listener should preserve acquisition, degrade display if necessary, and report loss.

### 5.10 Explicit User Control

Potentially disruptive actions shall require explicit user action whenever practical.

Examples:

- Starting Channels
- Applying restart-required configuration changes
- Overwriting files
- Enabling recording

---

# Part IV — Channel Model

## 6. Channel Identity

Each Channel shall have:

- A unique internal Channel Identifier
- A user-visible Channel Name
- A Channel Kind
- Configuration
- Runtime state

Channel Names are user configurable and shall be **unique** within a workspace
(§71, ADR-014): the name appears in generated recording filenames (§59), so two
Channels sharing a name could collide on a rotating recording destination.
Uniqueness is enforced at add-channel, at rename, and on profile load. A
Channel can be renamed only while it is Stopped. A Faulted Channel keeps its
run until it is stopped. A run's recording
files, their lock and its log lines carry the name it started under, so a
rename at any other time is refused, and the window shows the kept name and
why. In the window, the Name box can be edited only while the Channel is
stopped (ADR-089).

## 7. Channel Kinds

Supported Channel Kinds:

```rust
enum ChannelKind {
    Serial,
    Udp,
}
```

## 8. Channel States

Supported Channel states:

```rust
enum ChannelState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Faulted,
}
```

### 8.1 Stopped

The Channel is inactive.

- Interface closed
- No reception
- No recording

### 8.2 Starting

The Channel is attempting to become operational.

Examples:

- Opening serial port
- Binding UDP socket

A Stop while Starting withdraws the open (§9). An open cannot be cancelled
once the OS call has begun, so the call runs on until it returns; what it
opened is then closed rather than run.

### 8.3 Running

The Channel is operational.

- Interface open
- Reception may occur
- Recording may occur if enabled

### 8.4 Stopping

The Channel is shutting down.

Examples:

- Closing serial port
- Closing socket
- Flushing recording buffers

### 8.5 Faulted

The Channel encountered an unrecoverable error that prevents normal operation.

A Faulted Channel may be returned to Stopped by user action.

## 9. State Transitions

Permitted transitions:

```text
Stopped → Starting → Running
Starting → Stopping → Stopped
Running → Stopping → Stopped
Starting → Faulted
Running → Faulted
Faulted → Stopping → Stopped
```

A Channel's state is decided in one place, and every readout derives from it.
A Running Channel whose transport faults reads Faulted. A Channel being
stopped reads Stopping until the Stop lands, even if it had faulted, and a
second Stop meanwhile is refused.

Each start and stop has an operation identity that is never reused. A result
that belongs to an operation the Channel is no longer in — an open a Stop
withdrew, or one from before the Channel was removed and added again — changes
nothing, apart from closing what it opened.

Forbidden direct transitions:

```text
Stopped → Running
Running → Starting
Faulted → Running
```

### 9.1 Auto-Reconnect

A Channel with **auto-reconnect** on starts again by itself after a fault that
ended it while it was meant to be Running, instead of remaining Faulted. With it
off, a Faulted Channel stays Faulted until the user acts (§8.5). This adds one
transition, taken **only** when auto-reconnect is on:

```text
Faulted → Starting   (auto-reconnect only, after a backoff delay)
```

Auto-reconnect is turned on or off per Channel (`ReconnectPolicy`, §80.1) and
is **on by default** (ADR-081), so a long unattended log outlives an unplug.
Linemon does not reconnect: pressing Start is how it is used. Auto-reconnect
applies to Serial (covering USB hot-plug, §14.4) and UDP Channels. Each attempt
emits a reconnect event (§137).

An attempt reopens straight from Faulted (`Faulted → Starting`), with no
Stopped between and no `ChannelStopped` event. It first finishes closing the
faulted run, so a serial port is free before the reopen, and that run is
settled — its summary, and whether its recordings finished closing — before
the new run can reach Running. A closing that does not finish in time counts
for the exit as an incomplete Stop does (§113).

The attempt takes over the faulted run's hold on its port or address
(§110.1): it is not refused by the run it replaces. A user's Start after a
Stop is, until that run's work has ended.

A Stop during an attempt withdraws it, and the Channel ends Stopped with no
retry pending. Turning reconnect off withdraws an attempt already under way
for good: turning it back on later cannot let that attempt land. It never
affects a Start the user asked for.

**The retry pace** is 1 s, doubling to 30 s: each failed attempt doubles the
wait up to the longest, and attempts go on at the longest until the Channel
starts. Nothing gives up (ADR-072). A recording's reopen uses the same pace
(§56), and it is not a profile setting.

A successful reconnect does not end the sequence until the Channel has stayed
up for 60 s (ADR-058). A fault within 60 s of a successful reconnect continues
it: the next attempt number and the next backoff step. The 60 s run from the
moment the reconnect's start succeeds, not from when the attempt began, so a
slow reopen followed by an immediate fault continues the attempt count and the
backoff. Only 60 s of staying up, or a manual stop, starts the count and the
backoff over. A device that connects and drops repeatedly is therefore retried
at a growing interval, instead of at the shortest delay for ever.

**In the GUI, reconnect is a visible, confirmed choice** (ADR-045):

- Each Channel's interface settings show a "Reconnect automatically" checkbox,
  with its behaviour stated in words.
- The first time recording is enabled on a Channel with reconnect off, an inline
  choice appears, pre-selected to on, and the user confirms either way. A saved
  profile never changes without the user choosing it.
- Status states the attempt in words — "Reconnecting — attempt 3, next try in
  8 s" — never by colour alone.

## 10. Start and Stop

Start and Stop are Channel-level commands.

### 10.1 Start

Start shall:

- Open the underlying communication interface.
- Begin receiving data.
- Reset the byte counter (§25) and begin recording if configured (§79).

### 10.2 Stop

Stop shall:

- Close the underlying communication interface.
- Terminate data reception.
- Attempt to flush accepted recording data.

## 11. Display Pause and Resume

Pause and Resume are display-level commands, not Channel-level commands, and they
apply to the Channel's one Display View (§48). Pause state is runtime-only and is
never persisted in a Profile (§69).

Display states:

```rust
enum DisplayState {
    Active,
    Paused,
}
```

Display Pause shall not affect:

- Interface state
- Reception
- Recording
- The byte counter / liveness

## 12. Recording State

Recording state is independent of Channel state.

```rust
enum RecordingState {
    Disabled,
    Enabled,
    Faulted,
}
```

A Channel may be Running while Recording is Faulted.

## 13. Pending Configuration Changes

Some configuration changes require interface reinitialization.

Examples:

- Serial baud rate
- Serial parity
- Serial stop bits
- Serial flow control
- UDP bind port

When such a change is made while a Channel is Running:

- The change shall be accepted into pending configuration.
- The active interface shall continue using current settings.
- The Channel shall indicate pending changes.
- The user shall explicitly apply pending changes.

Applying pending changes shall perform one coordinated restart:

```text
Stop Channel
Apply Configuration
Start Channel
```

The byte counter (§25) resets only because the interface was stopped and started.

---

# Part V — Transport Requirements

## 14. Serial Channels

### 14.1 Configurable Serial Parameters

Serial Channels shall support:

- Port Name
- Baud Rate
- Data Bits
- Parity
- Stop Bits
- Flow Control

Baud Rate shall support both:

- Standard selectable values
- User-entered custom values

Standard values should include:

```text
4800, 9600, 19200, 38400, 57600, 115200
```

Any other rate, faster or slower, is typed, in up to eight digits.

The editors offer only what a port opens with: parity None, Even or Odd, and 1
or 2 stop bits (ADR-074). A profile may still hold Mark or Space parity or 1.5
stop bits; the editor shows such a value as not supported until another is
chosen, and the Channel cannot start with it.

**XON/XOFF removes two bytes (ADR-078).** Flow Control may be None, XON/XOFF or
RTS/CTS. With XON/XOFF, the port uses 0x11 and 0x13 to pause and resume sending
and takes them out of the received data. A Channel receiving with it never shows
or records those two bytes, and Linemon never shows them; every other byte is as
received.

### 14.2 Serial Control Signals

When supported by the operating system and hardware, Listener shall display:

- CTS
- RTS
- DSR
- DTR
- DCD
- RI

Listener shall permit manual control of:

- RTS
- DTR

CTS, DSR, DCD, and RI are normally input/status lines relative to Listener and are not directly controlled by Listener.

Manual RTS/DTR changes shall not affect:

- Reception
- Recording

### 14.3 Live Control-Line State and Control

Control-line handling is a first-class troubleshooting surface, not just an
open-time setting. While a Serial Channel is Running:

- **Output lines RTS and DTR** are settable at open (§74 `rts`/`dtr`) **and
  live-toggleable** via runtime commands (`SetRts`/`SetDtr`, §136).
- **What is shown for an output** is what Listener last set: an output cannot be
  read back. A line the profile leaves unset is set low at open (ADR-073),
  except RTS under RTS/CTS flow control, which the driver sets and which is shown
  as set by flow control, with no control. On Windows the driver keeps it high,
  so it is shown high; elsewhere the driver moves it and its level is not shown.
- **Where they are shown.** A Channel's interface settings are two lines, the
  same as Linemon's (§50.3, ADR-074): the port, baud rate and framing as
  drop-downs, then Flow and the control lines. Each input line is a circle
  filled when high and hollow when low, its name in the ordinary text colour.
  The lines are greyed out with a sentence saying why while the port is not
  running. In a narrow pane each line wraps.
- **Input lines CTS, DSR, DCD, RI** are **live-monitored**; a change is reflected
  in Channel status/snapshot and signalled by `ControlLinesChanged` (§137).

The full state is reported as a unit:

```rust
struct SerialControlLines {
    rts: bool, dtr: bool,                        // outputs (Listener drives)
    cts: bool, dsr: bool, dcd: bool, ri: bool,   // inputs (device drives)
}
```

Control-line polling is bounded and shall not interfere with reception (§100).

### 14.4 Port Discovery and Hot-Plug

Listener shall **enumerate available serial ports** for selection (a bounded
blocking operation, §97.1) and shall also accept a **manually entered** port name
for uncommon or virtual ports it did not enumerate. Ports may appear and disappear
at runtime (USB-serial adapters): a port that vanishes faults its Channel (§94);
**auto-reconnect** (§9.1), if enabled, reopens it when it returns.

### 14.5 Electrical Standards

An RS-422 or RS-485 adapter converts the signals in hardware and appears to the
system as an ordinary serial port, so Listener uses it as it uses an RS-232 port
(talker ADR-088). RS-422 receives on a pair of its own. RS-485 shares one pair
between sending and receiving, and Listener only receives: an adapter that
switches direction by itself needs nothing, and one that takes its direction from
RTS is held in receive with the RTS control of §14.3. Some such adapters stop
receiving while RTS is high.

## 15. UDP Channels

UDP Channels shall support:

- Unicast
- Broadcast
- Multicast

A UDP Channel shall receive complete UDP datagrams.

UDP datagram boundaries shall be preserved (as a reception/recording detail, §53); the payload is otherwise carried as ordinary stream bytes.

**Bind scope is stated in words** (ADR-047). The UDP editor lists the host's
local addresses and labels the all-interfaces choice "All interfaces (reachable
from the network)". The line under the Channel's name gives the mode, address
and port, as in "UDP unicast 0.0.0.0:10110", and its hover says who can reach
the address.

**Request shared port.** A broadcast or multicast Channel may request a shared
port, off by default, so another program can bind the same port. Listener sets
the platform's address-reuse option before binding and status reports whether
the OS applied it. Sharing is not offered for unicast, where the OS delivers
each datagram to only one of the sharing sockets: the choice stays in place,
disabled and unticked, and says in words that it is for broadcast and
multicast only.

**A port that is not shared is held.** A UDP port opened without "Request shared
port" is kept from other programs: on Windows the socket sets SO_EXCLUSIVEADDRUSE
before binding, so nothing else can bind one address on a port held on all
interfaces and take its unicast datagrams (ADR-079). Linux refuses that bind
already; macOS has no such option.

On Linux a UDP Channel always requests a per-datagram software receive timestamp
with `SO_TIMESTAMPNS` and uses it as the arrival wall time (§26, ADR-077). A failed
request, or a datagram without the metadata, falls back explicitly to post-read wall
time and is counted as such. Windows and macOS have no such timestamp and use the
post-read wall time. This is not a hardware timestamp. The event log says once, as the
Channel starts, where its arrival times come from (§118). Linux also exposes a per-socket `SO_RXQ_OVFL` drop count;
unsupported platforms report that the counter is unavailable rather than reporting a
synthetic zero (§101).

## 16. TCP Listener and TCP Connection Channels

TCP receive is deferred (Appendix A, ADR-047). This release has no TCP Listener
or TCP Connection Channel.

---

# Part VI — Stream Input

## 17. Input Processing Model

A Channel processes received data as a single **verbatim byte stream**. There is no per-Channel mode switch — the stream is the only model, and there is no Message Mode (ADR-010).

## 18. Stream Processing

In stream processing:

- Data is processed as a continuous sequence of bytes, in arrival order.
- No Message boundaries are recognized; the bytes are never reframed or buffered into records.
- Datagram boundaries (UDP, §15) are preserved as a reception/recording detail only; they do not segment the stream for display.
- The stream is displayed (§40–46), searchable (§50.2), and recordable (§51–59).
- There is no Message Numbering and there are no per-Message timestamps; liveness is measured in bytes (§25, §166).

## 19. Message Mode

_Removed. `Listener` has no Message Mode; all input is a verbatim stream (§17–18)._

## 20. Extraction Methods

_Removed. There is no Message Extraction. The former `ExtractionConfig` (`Stream` / `Delimiter` / `FixedLength` / `Protocol`) and the `MessageExtractor` trait (§139) are gone; received bytes are a verbatim stream (§17–18)._

## 21. Delimiter-Based Extraction

_Removed (see §20)._

## 22. Fixed-Length Extraction

_Removed (see §20)._

## 23. Protocol-Based Extraction

_Removed (see §20)._

---

# Part VII — Stream Reception Facts

## 24. Message Number

_Removed. There are no Messages, so there is no Message Numbering. Liveness is byte-based (§25, §166)._

## 25. Total Byte Count

Total Byte Count is the number of bytes a Channel has received since it was Started. It is protocol-independent, monotonic while the Channel is Running, and resets on the next Start. It anchors the byte-based liveness readouts (§166).

## 26. Chunk Arrival Time

Each received chunk/datagram carries one `ChunkTime` (§133). Every transport captures
its monotonic member immediately after the OS read returns and before copying into the
owned payload. That post-read monotonic point drives ordering, activity, inter-read
gaps, and elapsed-time telemetry. It is never replaced by a kernel timestamp.

The wall-clock member defaults to the paired post-read `SystemTime`. A UDP Channel on
Linux uses kernel software receive timestamps (§15); when one accompanies the
datagram, it replaces only the wall-clock member and records
`KernelSoftware` as its source. Serial Channels and UDP Channels on Windows and macOS
use the post-read time; on Linux, a failed request or a datagram without metadata
uses and counts the post-read fallback. The actual source and sample
counts are visible in Channel telemetry and the completed-run report (§91.2).

This is a reception fact, not a per-Message timestamp (there are no Messages). It
drives the activity monitor (§166), inline Mark annotations (§50.2), and, when
enabled, the recording timestamp sidecar (§57).

> **Precision is not accuracy.** A finer timestamp resolution selects how finely a
> time is displayed and stored; it does not guarantee timing accuracy. Post-read
> Serial/UDP times include OS scheduling and driver-buffering jitter. Linux
> software UDP timestamps can remove the post-receive userland scheduling portion,
> but remain kernel/software, datagram-granular times rather than per-byte or hardware
> wire times. See §133.

## 27. Reception Duration

_Removed (a per-Message concept)._

## 28. Integrity Metadata

_Removed. Integrity checking belonged to decoders, which are removed (§29); the `IntegrityScope` / `IntegrityStatus` / `IntegrityMetadata` types are gone._

---

# Part VIII — Decoder Architecture (not present)

## 29. Decoder Responsibilities

_Removed. `Listener` decodes nothing — it is a verbatim stream tool. The `Decoder` trait (§140) and all decoder selection/output/isolation rules are gone._

## 30. Decoder Selection

_Removed (see §29)._

## 31. Decoder Output

_Removed (see §29)._

## 32. Decoder Failure Isolation

_Removed (see §29)._

---

# Part IX — NMEA0183 Decoder (removed)

## 33. NMEA0183 Scope

_Removed. `Listener` no longer decodes NMEA0183. NMEA data is carried,
displayed, searched, and recorded as ordinary stream bytes. The spec reacquires the
`nmea0183` crate only to construct presentation-only ZDA Mark text (§50.2, ADR-025);
no received bytes are parsed through it._

## 34. NMEA Message Boundary Requirement

_Removed (see §33)._

## 35. NMEA Metadata

_Removed (see §33)._

## 36. NMEA Checksum Validation

_Removed (see §33)._

## 37. NMEA Validation Modes

_Removed (see §33)._

## 38. NMEA Proprietary Sentences

_Removed (see §33)._

## 39. NMEA Multi-Sentence Groups

_Removed (see §33)._

---

# Part X — Display and Rendering

## 40. Display Architecture

Display is presentation-only.

Display functions shall not modify:

- Incoming bytes
- Recorded data

## 41. Display Source

A Display View operates on the received **byte stream** — the verbatim sequence of bytes as received (§17–18). There is a single source; the former per-view Stream/Messages source selector is removed. The Channel's one view renders that stream in its selected mode, switchable at any time (§42, §48).

## 42. Display Modes

Supported Display Modes:

```rust
enum DisplayMode {
    Raw,
    Rendered,
    Hex,
}
```

## 43. Raw Display

Raw Display shall present received data as represented by the selected Display Encoding.

Raw Display shall:

- Not perform newline interpretation.
- Not perform carriage-return interpretation.
- Not perform tab expansion.
- Not perform terminal-style cursor movement.
- Not perform whitespace expansion.
- Display all bytes using configured character rendering.
- Allow the space character to be replaced by glyph or escape sequence.
- Wrap at the display boundary. A recording is never hard-wrapped (ADR-018).
- Not insert structure of its own (no synthesized boundaries or separators).

Raw Display is intended for forensic inspection.

## 44. Rendered Display

Rendered Display presents received data as text using terminal-style rendering rules.

Rendered Display may apply:

- Newline interpretation
- Carriage-return interpretation
- Tab expansion
- Control-character handling

## 45. Hex Display

Hex Display shall display each byte as two uppercase hexadecimal digits.

Grouping and spacing are configurable per view (`HexGrouping`, §78/§80.1): the
number of bytes per group and groups per line (0 = fit to the display width).

The two halves have different reach (ADR-038/ADR-040):

- **Bytes per group is rendering.** Those bytes run together and only groups are
  separated, so the grouping appears in a Display Recording (`.disp`) exactly as
  on screen. A group is never broken by a read-chunk boundary, and the bytes
  after a `Mark` (§50.2) start a fresh group.
- **Groups per line is view layout.** It shall not reach a recording, which is
  never hard-wrapped (§54). A configured count shall be reduced when the pane is
  too narrow to show it, and 0 fills the pane; in every case **no displayed row
  shall split a byte** or begin or end with a group separator.
- **A `Mark` takes a row of its own (ADR-042).** Hex is a fixed-width grid, and
  reading a field down a column across rows is what the mode is for; a `Mark`
  spliced into a byte row is as wide as its text, so everything after it lands
  at an unpredictable column. The byte run shall therefore break **at the byte
  the `Mark` targets** — not at the next row boundary, since a `Mark` identifies
  a byte and a coarser placement would answer a different question. The short
  row that results is explained by the `Mark` sitting on the line below it.
  A `Mark` wider than the pane may still overrun; that cuts `Mark` text, never a
  byte.
- **A byte row is bounded by columns as well as by count (ADR-041).** A row
  shall end when the next byte would exceed the pane width as well as when the
  byte budget is spent. With `Mark`s on their own rows the two bounds normally
  agree; the column bound is the renderer holding the pane limit itself rather
  than inheriting the resolved byte count.

## 46. Character Rendering

Character Rendering options shall include:

- Native
- Token
- Glyph
- Hex Escape

Examples:

```text
[CR], [LF], [TAB], [NUL], [SP]
␍, ␊, ␉, ␀, ␠
<0D>, <0A>, <09>, <00>, <20>
```

## 47. Display Configuration

Display View configuration may include:

- Display Mode
- Display Encoding
- Font
- Foreground Color
- Background Color
- Wrapping Mode
- Character Rendering

## 48. Display View

_Amended by ADR-023: one logical Display View per Channel._

Each Channel has exactly **one** Display View. Raw, Rendered, and Hex are that
view's switchable **modes** (§42), not separate simultaneous views; the per-view
settings of §46–§47 and the pause of §50 apply to this single view, so "the view
is paused" and "the Channel's display is paused" mean the same thing.

A profile saves the view as the `display.view` table (§78; ADR-060). A profile
saved with the earlier `views` list still loads: its first view is kept, with a
warning when it had more than one. Multiple simultaneous views (e.g. Raw + Hex
side by side, each independently paused) are deferred — Appendix A.

## 49. Metadata Display

_Removed. There are no Messages and no per-Message metadata to display; a view shows the stream bytes only._

## 50. Display Pause

When Display is Paused:

- Channel operation continues (reception is never interrupted).
- Recording continues if enabled.
- The view stops accumulating new stream bytes; on Resume it continues from live data, with no backfill of the gap.

## 50.1 Sink Subsampling

_Removed. Subsampling was a Message-oriented filter (`.dat` → `.ssdat`); with no Messages it does not apply. Raw recording is byte-exact and full-fidelity-or-off (§53); Display recording captures the rendered stream (§54)._

## 50.2 Find and Triggers

A **Match Rule** scans the received **byte stream** with a predicate; on a match it fires one or more **Actions**. Rules are per-Channel and **presentation/control only** — they never modify the stream, recordings, or reception (§40, §103, §116).

**Match conditions** (one condition per rule; compound AND/OR/sequence logic is deferred):

```rust
enum MatchCondition {
    BytePattern { pattern: Vec<u8> },   // a byte/hex/text sequence, scanned across the stream
    Idle { timeout: Duration },         // no data received for `timeout` (timer-based)
    AnyByte { bytes: Vec<u8> },         // any one byte from the set, at the start of each run of them
}
```

`BytePattern` scans the live stream and matches **across receive-chunk boundaries**, however many reads a pattern spans: the runtime retains the newest bytes of the stream (the longest enabled pattern minus one byte, which may span several short reads) and scans them joined to each new chunk, reporting matches once. A match that only completes because of that carry — its first byte lay in an earlier chunk — is a **boundary split**: it is recovered (not lost), its firing anchors on the match's true start offset, and it is **measured** so an operator can see read boundaries splitting their patterns. Every boundary split increments a monotonic `match_boundary_saves` counter exposed in the Channel's stats and snapshot (*how often*). The first split of a run also records an event Diagnostic naming *where* (the stream offset) and *why* (the chunk-boundary split); later splits in that run are counted but not noted, so a pattern that straddles reads constantly cannot flood the log. `Idle` uses the per-Channel activity monitor (§166): it waits on the earliest exact monotonic deadline, fires once when the stream has been quiet for `timeout`, and re-arms when data resumes. The wait is an ordinary deadline wait on every platform, so on Windows a rule can fire up to about 16 ms late (ADR-030, amended). An arrival before the deadline cancels that wait. At or after the deadline, Idle fires before the queued arrival is processed. The arrival timestamp determines the ordering even under backlog. (The former `DecodedField` and `MessageSize` conditions are removed with the decoder/message infrastructure.)

`AnyByte` fires on any one byte from its set, once at the **first byte of each unbroken run** of set bytes, so a burst of line noise fires once (ADR-084). Each firing is a one-byte match at that byte, so a Timestamp, a Begin or a Stop is placed at it. Whether the previous read ended inside a run is kept, so a run that crosses reads fires once and the firings depend only on the stream. A set can never split across reads, so it has no boundary splits. An empty set is refused (§71), and a set lists at most 256 entries, one per byte value. As a Record trigger, an `AnyByte` Stop is refused with a Begin pattern that holds a set byte before its last byte, since a run starts inside that pattern (ADR-064); an `AnyByte` Begin has no inside and never conflicts.

**Actions:**

```rust
enum MatchAction {
    Record { target: RecordTarget, control: RecordControl }, // begin at the match's first byte, stop after its last
    Mark { timestamp: Option<MarkTimestamp> },               // marker + optional inline arrival annotation
    Notify { severity: DiagnosticSeverity },                 // raise an event/warning (§92–94)
    PauseDisplay {},                                         // freeze the display view
}

enum RecordTarget { Raw, Display, Both }
enum RecordControl { Begin, Stop }

// The inline arrival-time annotation a Mark splices next to the matched pattern.
struct MarkTimestamp {
    position: MarkPosition,
    style: MarkTimestampStyle,
    format: TimestampConfig,
    separator: String,
}
enum MarkPosition { Before, After }
enum MarkTimestampStyle { Plain, NmeaZda { talker: String } }
// Plain mirrors talker's toggles in local time; ZDA reads include_millis only.
struct TimestampConfig { include_date: bool, include_millis: bool, include_timezone: bool }
```

- **Record** takes effect at its match, not at the end of the read (ADR-064). A Begin starts the recording at its match's first byte, and a Stop ends it just after its match's last byte, so both triggers are in the recording. The same stream records the same bytes however the transport split it into reads, including a trigger split across two reads, whose first bytes come from the few bytes the matcher keeps for cross-read matching. Actions inside one read apply in stream order, not rule order. A Begin while recording does nothing. A Stop with no active recording rearms a Faulted tap for automatic Begin (§56.1); otherwise it does nothing. This holds for the Raw and the Display recording alike, and the Display recording keeps the inline Mark timestamps inside the recorded span. No bytes before a Begin trigger are recorded; there is **no pre-match backfill** (§158), and pre-trigger capture is deferred. An `Idle` rule's Record action has no place in the stream and acts between reads.
- **Order and limit** (ADR-065). Matches fire in stream order of their first byte, and matches starting on the same byte fire in rule order. One read fires at most 4,096 matches (`MAX_FIRINGS_PER_READ`); later matches in that read do not fire and are not acted on. The first time this happens in a run a warning is recorded, and later ones are only counted, as `match_limit_hits` in the Channel's stats, snapshot and run summary (ADR-089). A read cut off this way is the one case where what a rule set does depends on read boundaries.
- **Mark** correlates the match into the display and the Display Recording (`.disp`), plus a tagged event (§137). It is **never** written into the raw `.raw` byte stream, which stays byte-exact (§49, §53). A bare `Mark` (`timestamp = None`) writes a marker line, `‹MARK rule='<name>' offset=<n>›` on a line of its own, into the view and the view's `.disp`, placed just before its match, so it goes into whatever recording span the match's bytes go into (ADR-064). A rule with no name leaves out `rule='…'`, and an `Idle` firing, which has no match, leaves out `offset=…` (ADR-086). A match whose first byte was already released has its line placed at the start of the read where it completed (see Placement below). An Idle marker line resets tab and Hex positioning and leaves incomplete characters pending. A bare `Mark` from an `Idle` rule is written to the `.disp` between reads, and the view shows it after the last byte it holds; a paused view does not show it. When `timestamp` is `Some`, `Plain` splices the matched chunk's local arrival time, formatted per `TimestampConfig` (time-of-day always shown; date, milliseconds, and local UTC offset independently toggleable). `NmeaZda` instead splices `$<talker>ZDA,<hhmmss[.sss]>,<dd>,<mm>,<yyyy>,<zone-hours>,<zone-minutes>*XX`: time/date are UTC, and the zone fields are NMEA 0183's local zone: the hours and minutes added to local time to get UTC, which is the opposite sign to an ISO 8601 offset, so a zone east of Greenwich is negative and the minutes take the hours' sign (UTC−5 is `+05,00`; UTC+5:30 is `-05,-30`). An offset outside minute precision or the supported ±13:59 range leaves both zone fields empty. Standard two-character talker IDs and custom 1–32-character printable ASCII IDs are accepted; whitespace/control characters and NMEA framing characters `$ ! , *` are invalid. IDs longer than two produce explicitly custom ZDA-shaped output.
- `Before` attaches immediately before the match's first byte; `After` attaches immediately after its final byte. A Mark anchored on any byte of a multi-byte character (UTF-8, or UTF-16 including a surrogate pair) is placed against the whole character: Before goes before it and After goes after it. Hex view places it at the byte. `separator` is appended after either style and may contain CR/LF. Rendering honors those controls and resets Raw wrap state, Rendered tab columns, and Hex continuation before subsequent data. The style-generated ZDA has no trailing CR/LF of its own. All styles are text insertions in every view mode, not on-screen byte-range styling (contrast removed `Highlight`, ADR-015).
- **Placement** (ADR-102). The view and the Display recording take the stream's bytes only once they are released, and both place each Mark on that one stream, so they agree however the transport split it into reads. At the end of a read, the shortest tail that could still begin a match of a rule placing something before its match (a Before timestamp or a marker line) is held back: at most that pattern's length minus one byte, and usually nothing. The next read releases it, with any Mark before the match's first byte. Held bytes are released sooner by a quiet-time firing, a Pause, a Record action on the Display recording in the read, the Display recording beginning or stopping, and the end of the run, and at the latest 200 ms after they arrived. A match whose first byte was already released has its Before timestamp or marker line placed at the start of the read where it completed. Released bytes keep their arrival time, so a rotating recording files them in the period they arrived in, and the view shows them only if it was not paused when they arrived. This holds for bytes an earlier read held that are released with a read driving the Display recording. A Begin trigger whose match started in bytes released before its read reaches back for them, but their arrival time is not kept: they take that of the oldest byte released with the read, so the recording's times stay in order. The Marks on one byte are placed in the order one whole read would fire them. A Mark belongs to a recorded span only if its byte does: one on the byte just after a Stop trigger is not written to the stopped file. The `.raw` is never held back.
- **Notify** raises a diagnostic event/warning (§92–94) that names its rule, as `match rule '<name>' fired on channel <channel>`, so two Notify rules on one Channel can be told apart; a rule with no name reads `match rule fired …`. A rule that keeps firing writes its first firing at once, then at most one line every 5 minutes, which adds `(still firing: N more times since the last line about it)`, and at the stop a last line with the firings not yet written (ADR-108). The recent-matches log (§165) still lists each recent firing. **PauseDisplay** freezes the display view (§50); reception and recording continue.

**Editing** (ADR-083). The GUI edits a Channel's rules under **Configure triggers and actions**, inside Configure display below Scroll buffer, whose header counts the rules. Each rule, a trigger and the actions it initiates, shows its on/off checkbox, its name, its trigger (Pattern, typed as text with `<XX>` for a control byte; Any byte of, typed as hex bytes and ranges such as `00-08 0B 0C 0E-1F 7F`, with presets for the control bytes except tab, CR and LF, all control bytes, and the bytes above 7F; or Quiet for, in seconds from 0.1 to 86,400) and its actions (Timestamp, Marker line, Record, Notify, Pause display), each with its own settings. Every condition and action above can be made there, so every rule a profile holds is shown and editable. A Timestamp on a Quiet for rule is flagged, since it has no pattern to sit beside. Changes take effect with Apply & Restart, unlike the display settings around them, and the section opens with a line saying so.

**Configuration** (persists in profiles):

```rust
struct MatchRule {
    name: String,
    condition: MatchCondition,
    actions: Vec<MatchAction>,
    enabled: bool,
}
```

Rules are part of `ChannelConfig` (§72) as `match_rules: Vec<MatchRule>`.

**Evaluation and constraints.** `BytePattern` rules evaluate as bytes arrive (the scanner keeps a carry of the newest `pattern.len() − 1` stream bytes, however many chunks they came from); `AnyByte` rules evaluate as bytes arrive too, keeping only whether the last byte was in the set; `Idle` uses one recomputed earliest-deadline wait, not a periodic rule poll. Evaluation is bounded and shall not stall reception (§100). Listener is not hard real-time (§126). One condition per rule; no cross-channel rules; no pre-trigger capture — all deferred.

## 50.3 Linemon

Linemon is a program for looking at one stream (ADR-070). It is built from this
crate as `linemon`, beside `listener` and `listener-gui`, and runs on its own:
it is not opened from Listener, and Listener need not be running.

- **Source.** Linemon reads one serial port or one UDP port. Only that port is
  open. Closing Linemon closes the port.
- **Start and Stop.** Start opens the port shown in the bar. Stop closes it and
  leaves the display as it is.
- **Reopen port on start.** With this ticked, Linemon opens the port it last
  had when it starts. With it unticked, Linemon waits for Start. It starts
  ticked.
- **Choosing a port.** A drop-down lists the serial ports, with a box at its
  foot for a port name the system did not list. On Windows, where port names
  ignore case, a typed name is put in capitals. For UDP, − and +
  beside the port number move it one down or up.
- **Settings.** For a serial port the bar has two lines: the port with its
  baud rate, data bits, parity and stop bits, then flow control with the
  control lines (§161). RTS and DTR are buttons that set them; CTS, DSR, DCD and
  RI are circles, filled when high. The lines are live while the port is open
  and greyed out otherwise. RTS and DTR start low at every open (ADR-073); under
  RTS/CTS flow control RTS has no button and reads "RTS high, set by flow
  control" on Windows, "RTS set by flow control" elsewhere.
  A queued line change is pending until the driver confirms it. Rejection
  identifies the port, line, requested level and error. The current level
  is unknown until confirmed. A replacement connection has its own state.
  While the port is not running, a sentence says that the lines show while the
  port is open. The baud list ends with a box for any other
  rate. For UDP the bar has two lines, as a channel's editor has: the port
  number with the binding address after it, then the mode with port sharing
  and, for multicast, the group after it.
  There is no Apply button: while Linemon is started, every change takes effect
  at once. A value typed into a field takes effect when the field is left or
  Enter is pressed, so a half-typed value never opens a port. While Linemon is
  stopped, a change takes effect at the next Start.
- **A port another program has.** Linemon cannot see which program holds a
  port, Listener included. Opening it fails with the system's reason, which the
  status line shows.
- **A port that fails.** Linemon never retries or reopens a port by itself, as a
  Channel with reconnect on does (§9.1). When the port fails, for example when
  an adapter is unplugged, the status line says why, and Start opens it again.
  A failure also refreshes the serial port list, so a removed adapter shows as
  not found and the status line says the port is no longer in the list. A port
  that opens while not in the list refreshes it too.
- **Display.** Linemon shows the stream in Raw, Rendered or Hex (§42–§47), with
  the view controls a Channel's display has. The data stays on screen when the
  port or a setting changes, and a marker line records each change, naming the
  port and its settings. A serial marker gives the whole settings line: the
  port, its framing, its flow control (none included) and the RTS and DTR
  levels the open sets. A change of RTS or DTR writes the same line with the new
  levels, once the port reports the change, so each marker reads on its own and
  a reopen that puts the lines back low shows. A change that leaves no port
  chosen while started, such as choosing Serial before a serial port, closes
  the port and is marked too. The status line then says to choose a port, which
  opens as soon as it is chosen. **Clear** empties the display. With **Clear display on port change**
  ticked, a confirmed switch empties it too. It starts unticked.
  A failed open leaves the existing history intact. Bytes, line levels,
  errors and snapshots from earlier requests cannot update the new session.
- **Pause.** Pause stops the display, not reception. Bytes that arrive while
  the display is paused are not shown.
- **Copy.** Copy scroll buffer puts the whole scroll buffer on the clipboard, as
  it is displayed, marker lines included. Selecting text and pressing Ctrl+C
  copies part of it.
- **What it keeps.** Between launches, Linemon remembers whether it reads serial
  or UDP, each kind's settings, its view and both checkboxes, in its own saved
  settings, apart from Listener's. Whether the port was open is not kept:
  Reopen port on start decides that. Linemon has no Channels, profiles,
  recordings, run summaries or event log.
- **Limit.** The display holds at most the scroll-buffer size (§87) and drops
  the oldest data past that.

Linemon does no decoding (ADR-010). What it leaves for later is in Appendix A.

## 50.4 Pop-out display

A Channel's display can be popped out into a window of its own (ADR-071), to be
made as large as wanted or moved to another monitor.

- **Opening.** A Pop out button on the Channel's display opens it. Each Channel
  has at most one pop-out, and several Channels can each have one open at once.
  The main window keeps showing the Channel's display as well.
- **Data.** The pop-out shows the Channel's received bytes, the same as its
  display. It shows no insertions: no Mark timestamps (§50.2) and no other text
  spliced into the main display. When the Channel restarts, the pop-out clears,
  as the display does.
- **Controls.** The pop-out has Pause and Clear, and the view controls of the
  Channel's display: Hex, Rendered or Raw, the control-character marks for Raw,
  the hex grouping and line length, the font size, the colours and the font.
  The scroll-buffer size is not among them, since the pop-out shows the
  Channel's own buffer. Each control acts on the pop-out alone: pausing or
  clearing it does not pause or clear the Channel's display, and its view
  settings do not change the Channel's. They are not kept: each pop-out starts
  with the Channel's own display settings, and closing it forgets any change.
- **Resume.** Resume shows live data again, from the newest bytes, and what
  arrived while the pop-out was paused, as far back as the Channel's display
  still holds it.
- **Paused through a restart.** A paused pop-out keeps its picture when the
  Channel restarts, and shows the new run when Resume is pressed.
- **The Channel's display paused.** The pop-out shows the bytes the Channel's
  display holds, and a paused display (§50) takes in no new ones. So pausing the
  Channel's display pauses its pop-out too, and the pop-out says so; the bytes
  that arrive meanwhile appear in neither.
- **What it does not do.** The pop-out does not change the Channel's settings,
  start or stop it, or record. A display recording (§54) follows the Channel's
  own view, never a pop-out's.
- **Closing.** Closing the pop-out's window closes it. Removing the Channel
  closes its pop-out.

---

# Part XI — Recording

## 51. Recording Overview

Recording is optional persistent output associated with a Channel. Recording is
not a Channel state; a Channel may be Running with recording Disabled, Enabled,
or Faulted (§12).

There are two independent recording systems, with different inputs, pipeline
positions, and guarantees:

- **Raw Recording** — byte-oriented; taps the received-chunk stream directly.
- **Display Recording** — rendered-output-oriented; consumes the display view's
  output *after* rendering.

Each is configured, queued, and faulted independently per Channel. Neither is an
inline pipeline stage. Both are concurrent consumers and shall never stall
reception (§100).

## 52. Recording Modes

Raw Recording (§53) and Display Recording (§54) are configured **independently** —
each is enabled or disabled on its own, with its own destination and options (§79,
ADR-013). There is no single `RecordingMode` enum: a Channel runs neither, either, or
both at once, and each has its own state, queue, file, and fault status. Raw is the
primary recording; Display is optional.

## 53. Raw Recording

Raw Recording writes received bytes exactly as received.

**Position:** it consumes the transport's `ReceivedData` chunk stream directly. It does not depend on message boundaries (there are none, §17–18).

Within each segment (§56.1), Raw Recording shall preserve:

- Byte values
- Byte ordering
- Datagram / chunk ordering

The byte-stream artifact shall contain received payload bytes only. Optional
timestamps (§57) shall **not** be interleaved into the byte stream — doing so
would destroy byte-exactness. When enabled, timestamps are written to a separate
sidecar index keyed by byte offset.

Raw Recording is authoritative for the data it contains. It is **not** guaranteed
complete under sustained overload — see §56.1.

A raw recording is written with the **`.raw`** extension (§59), and every segment is full-fidelity — byte-exact and contiguous — or not written at all. There is no subsampling (§50.1 removed): `.raw` replaces the former `.dat`, and the message-framed `.ssdat` variant is removed.

## 54. Display Recording

Display Recording writes the rendered output of the Channel's display view
(`RenderedOutput`, §141), after rendering. It is a fan-out consumer (§102),
post-render.

It may include character-rendering transformations, visible control-character
representations, and display formatting. It is explicitly not byte-exact and is
not a substitute for Raw Recording. Because the artifact is already formatted, any
inline arrival annotations a `Mark` produces (§50.2) are already spliced into rendered
text — the recorder writes what the display shows, verbatim, with no timestamp logic
of its own. (There is no separate per-chunk Display-Recording timestamp; the only
timestamping is the per-match Mark, §50.2.)

**Gap lines** (ADR-059). When recording resumes after a gap that lost bytes
(§56.1), the new `.disp` segment starts with one line,
`‹GAP <reason> · <start> to <end> · not recorded›`, where `<start>` is the first lost
byte's arrival time and `<end>` the first resumed byte's, both ISO 8601 local time
with milliseconds and the offset from UTC, such as `2026-11-13T14:02:04.000-05:00`
(ADR-063). It is written only when bytes were actually lost, only with the
recording's **Mark gaps** option on (the default, `mark_gaps`, §79), and never into a
Raw Recording, which stays byte-exact (§53).

## 55. Recording Start Behavior

Recording captures only data received while recording is Enabled. On enable:

- Previously received data shall not be backfilled from retention buffers or
  display history.
- The destination file is validated against the configured `OverwritePolicy`
  (§79). If the file exists and the policy forbids overwrite, enabling **fails**:
  recording remains Faulted and an error is surfaced. No existing file is
  clobbered (§121). The policy applies until the first successful open for
  this destination since the user's Start. Subsequent Begin operations continue
  that recording, including after a rule Stop, and so does an automatic
  reconnect (ADR-121). The next Start applies the policy again. Rotation, cap
  and recovery use new segments (§59).
- After an automatic reconnect, recording resumes only in the folder it was
  using. While that folder is missing, or another is in its place, recording
  stays in a gap (§56.1). Only a Start can choose a new folder.
- The first successful start writes a `.wiredata-destination` marker file in the
  recording folder (§59), which recovery later checks.
- The destination must not already be in use by another recording (§121, ADR-014).
  The recorder takes an OS advisory exclusive lock on the destination; if it cannot
  (another Channel here, or a second `listener` process, holds it), enabling **fails**
  as a recording fault and recording remains Faulted. This is a *recording* fault, not
  a Channel fault: reception continues and the Channel stays Running.

## 56. Recording Stop and Fault Behavior

A recording ends in three ways: user disable, Channel stop, or a finalization
abandoned at shutdown (§113). A fault does not end it (§56.1). When it ends, data
received after the stopping instant is not written, and the current segment is
finalized (flushed and closed) with whatever was written.

### 56.1 Faults, Gaps and Segments (acquisition-priority tiebreak)

Raw and Display recording each run the same controller independently (ADR-093).
One short gate commits admission, byte accounts, gap episodes and operation
completion together. File work runs in the recorder task; the receive task
only offers items through a bounded, non-blocking handoff.

- **Retiring recordings.** A Begin waits only for a conflicting predecessor.
  One batch of recording actions shares a cancellable two-second wait budget.
  The destination lock still controls admission. A lost finalizer means both
  incomplete recording evidence and incomplete finalization.
- **First opening.** Items may queue while the first file opens. Overflow closes
  admission immediately and preserves the accepted prefix. Every retry remains
  a First attempt until a file has successfully opened, including preparation
  of a destination with no marker (§55). A refusal settles Faulted.
- **Admission and memory.** The payload's backing allocation (including spare
  capacity) plus per-item overhead remains charged to
  the byte budget until the item allocation is released, including while an
  I/O operation holds it. Empty Display items still cost overhead. Arithmetic
  at admission is checked. After the Stop cutoff, no offer belongs to the session.
- **Payload accounts.** Every offered payload byte belongs to exactly one of:
  queued, in flight, successfully written but unconfirmed, confirmed, discarded
  without a payload attempt, or uncertain after an attempted operation failed.
  Raw uses received payload length; Display uses rendered UTF-8 length. Index
  entries and annotations are excluded. A partial write or a successful raw
  write followed by an index failure makes the attempted item uncertain. A
  failed annotation before payload dispatch leaves that payload discarded.
- **Live write failure.** Discard pending buffers after settling physical writes.
  Restore data and index to the last jointly confirmed lengths, starting with
  the existing append lengths after repair. If restoration cannot be verified,
  report an uncertain tail. Gap counts describe unconfirmed bytes (ADR-114).
- **A deleted file is a failed write** (ADR-110). Each write checks that the
  file still has a name. A write that lands in a file deleted while it was open
  fails, so every byte written after the deletion is uncertain and the
  recording goes into a gap. What the file held before is gone with it. A
  file system that cannot say, or says a file just opened has no name, is not
  checked.
- **A gap is an episode of unresolved continuity.** Overflow, write/open failure,
  missing destination or low disk space starts one episode. Further failures
  add detail with their own cause and can move its start to an earlier stream
  offset; they keep its original reason and do not count as new episodes. An
  open that fails again while its gap is open is a retry and adds no detail. The arrival time associated
  with the earliest affected offset stays with that offset, even if wall time
  moves backward. A fault before any bytes arrive has no invented byte position.
- **Recovery needs confirmation.** A successful reopen allows new admission
  unless an overflow cutoff or Stop still closes it. The first nonempty payload
  accepted after that reopen is the recovery candidate. Older accepted backlog
  cannot close a later gap. The candidate's display annotation is attempted once
  before its payload. A successful flush confirms it before any later payload
  is attempted; an already required rotation or terminal close can provide that
  confirmation instead. Opening or a successful write alone is not recovery.
- **Overflow during recovery.** Admission closes immediately. A later omitted
  span is provisional until the candidate is confirmed. Confirmation closes the
  old episode at the candidate and opens a new episode at that later omission.
  If the candidate fails, both spans remain one episode. This retains at most
  one episode, one candidate and one provisional later span.
- **Retry and instability.** Retries wait 1, 2, 4, 8, 16 and then 30 seconds,
  measured from the failed operation and disposal. Reopening alone does not
  reset the backoff; confirmed recovery does. Three distinct episodes within
  ten minutes latch the existing five-minute retry pace until Stop. A prolonged
  single outage cannot manufacture instability through repeated retries.
- **Flush and close.** A due flush runs before another payload, even under a
  permanent backlog. Successful flush/finalize confirms earlier buffered payload
  as handed to the OS; this is not a stable-storage guarantee. Failed
  confirmation makes that buffered payload uncertain. Successful cleanup after
  an earlier failure cannot upgrade uncertain bytes to confirmed. Close failures
  add visible detail even when an overflow episode already exists.
- **Stop.** The gate closes once, then the worker settles the outstanding effect
  and drains accepted backlog using normal rotation rules. It may complete an
  already dispatched open, or make one First attempt if accepted backlog needs
  it. It never starts another recovery retry after failure. The Stop fails if
  it discards accepted backlog, incurs uncertainty or its own finalize fails, or
  if it ends a gap that is still open and lost accepted bytes, leaving them
  uncertain or discarding them from the queue. A gap that only omitted bytes at
  admission, a pre-Stop failed close that left nothing unconfirmed, or a gap that
  recovered before the Stop ended does not make it fail. An outer shutdown
  timeout is never a clean finalize (§113).
- **Begin origin.** User Begin can retry Faulted using current settings. Byte
  rules, Idle and startup use automatic Begin: while Faulted they remain counted
  as firings but neither retry nor repeat the refusal diagnostic. Missing
  settings retain Faulted even without a recorder handle. Explicit Record Stop
  rearms automatic Begin. Begin while live is idempotent.
- **Evidence and delivery.** Episode counts come from the controller, independent
  of bounded report/event delivery. Losing an unread recorder notice increments
  a retained missing-notice count and latches incomplete recording evidence.
  The next report drain diagnoses it, snapshots and the final summary expose
  it, and the soak verifier refuses certification. This cannot reconstruct lost
  notices or guarantee delivery after process death. Reports from a retired
  recorder remain historical evidence; their generation cannot emit lifecycle
  events for a replacement recorder on that tap.

Gap offsets and times describe a conservative continuity envelope, not an exact
count of physically absent bytes: uncertain output can exist in the file.
The Display gap-line syntax (§54), raw payload bytes, sidecar format, destination
locking and file-naming rules remain unchanged. Under sustained overload,
reception takes priority and the recording explicitly loses continuity (§100).

### 56.2 Recording Size and Free Space

Listener never deletes recordings; retention is the operator's (ADR-043). So the
operator can see a drive filling during a long recording (extended logging,
§123), status/snapshot expose the current recording file, bytes written, the
total size of the recording's files, the free space on the destination's
filesystem, and — when rotation is configured (§59) — the time remaining until
the next rotation.

The sizes and free space are **polled periodically**, not checked on every
write, and the check runs where a hung drive or share cannot hold up reception
(§96). A failed check is itself reported, naming the Channel, and so is its
recovery.

Listener has no disk-space guard: a filling drive is shown, not acted on
(ADR-076, Appendix A). A full drive makes writes fail, which gaps the recording
like any failed write (§56.1).

## 57. Timestamp Recording

Timestamp recording is optional and is the only metadata a recorder writes.
Rationale: the recorded bytes are self-sufficient; original timing is the one
fact that cannot be regenerated from them.

- **Raw Recording:** each received block's arrival wall-clock time is written to a
  **sidecar index** (`.raw.idx`) keyed by byte offset; the `.raw` byte stream stays
  pure and byte-exact. The block's monotonic reading is used for ordering and
  liveness while running and is deliberately **not** recorded — it is meaningless
  once the process it was measured in has exited. The sidecar is written when
  `RawRecordingConfig.timestamp_enabled` is set, from the Raw recording editor or a
  profile. An offset is a **position in the `.raw` beside it**, not a count for the
  current run: appending to an existing recording continues from that file's end, and
  with rotation each period's file has its own sidecar counting from its own start
  (ADR-039). One line per received block, `<offset>,<wall_clock_nanos>`. A block's
  bytes are written before its index line. On reopening to append, index entries
  past the end of the `.raw` are trimmed and a half-written last line is dropped;
  the `.raw` is authoritative. When a removed line shows where its block began,
  the bytes from there on are reported as "N bytes at the end have no
  timestamp". The two files are written to disk separately, so after a crash
  the `.raw` can also run past the last index entry with no line to show it; a
  reader then takes those bytes as part of the last entry's block. Index offsets
  must increase. With timestamps off, overwriting removes the `.raw.idx`;
  appending keeps it, as it still describes the earlier bytes, and reports that
  the new bytes have no timestamp. A failed begin preserves the old data and
  index. Overwrite stages the replacement and commits the data last. An
  interrupted replacement or failed restoration blocks reuse pending
  inspection of `<file>.wiredata-replace` (ADR-114).
- **Display Recording:** the recorder writes the rendered text verbatim and adds **no**
  timestamps of its own. The only display timestamp is the per-match `Mark` timestamp
  (§50.2), which is spliced inline into the rendered text *before* the recorder sees it
  — so it appears identically in the live view and the `.disp` file.

No other metadata shall be recorded by default.

## 58. Recording During Display Pause

Display Pause (§11) shall not affect either recording system.
Raw Recording is entirely upstream of display. Display Recording consumes
rendered output independently of whether a view is presented on screen; pausing a
view's presentation does not pause its recording.

## 59. Recording File Management

Recording supports user-configurable **time-based file rotation** and a **size
cap**, and writes **numbered segments** after rotation within a period and after
every recovery (ADR-043). Listener never deletes recording files.

**Rotation period:**

```rust
enum FileRotationPolicy {
    None,    // single file (the destination is a file)
    Hourly,
    Daily,
}
```

When `None`, the recording writes to a single destination file. When `Hourly` or
`Daily`, the `destination` (§79) is treated as a **directory** and Listener
generates a new file at the start of each period.

**Generated filenames** are `<channel-name>_<start-time><ext>`, where:

- `<start-time>` is the period's start in **local time** (the operator's wall
  clock), at the **least resolution the period needs**: `Daily` → `YYYY-MM-DD`;
  `Hourly` → `YYYY-MM-DD_hHH`. (Local rather than UTC so filenames match the clock
  the operator reads; the DST edge — a repeated/skipped local hour at the change — is
  accepted and harmless to the byte stream.)
- `<ext>` identifies the file's contents:
  - **`.raw`** — raw data, byte-exact and contiguous (§53).
  - **`.disp`** — Display Recording (rendered text, §54).
  - **`.log`** — diagnostic/event log only (§114); not a Channel recording.

Example (Hourly, channel "GPS"): `GPS_2026-06-03_h08.raw`.

**Rotation boundary.** At each period boundary Listener finalizes the current file
(flush + close, §56) and opens the next. A rotation is a clean **file boundary, not
a gap**, unless the final write of the closed file fails (§56.1): each file stays contiguous and byte-exact for the data it contains (§56),
and recording does not backfill across the boundary (§158). Rotation only moves
forward: a period earlier than the current one (the clock stepped back) keeps
writing the current file, and no rotation reopens an earlier file.

**Size cap.** Each recording has a soft size cap (`size_cap`, §79),
2 GiB by default and at least 64 MiB. Listener starts the next segment before a
write that would exceed it, and never splits a received chunk, so every file
stays within its cap and every sidecar offset lands on a chunk.

**Segments.** A file continues as numbered segments: `GPS_2026-06-03_h08.raw`,
then `GPS_2026-06-03_h08_2.raw`, `_3` and so on; a single-file destination
`run.raw` continues as `run_2.raw`. A new segment starts at the size cap and at
every recovery from a gap (§56.1).

- Names are allocated under the destination lock (§121) by scanning what exists.
- Daily segments after the first use `_part0002`, `_part0003` and so on.
  Refuse number overflow.
- A file from an older version never stops a recording (ADR-122). Its suffix
  `_10` to `_23` can mean either an hour or a daily segment, so a file named
  that way is left as it is, under every overwrite policy: an hourly recording
  starts its `_hHH` file, and a daily one starts the next `_partNNNN` after it.
  Any other older file is continued as before.
- Recovery and rotation create fresh segments. A later Begin in the same
  period can append to this run's previous segment if under the cap.
- Numbering restarts each period.
- A `.raw.idx` takes its name from its `.raw`, and a segment number is taken
  if either exists.
- On a restart within a period, `AppendIfExists` appends to the highest-numbered
  segment only if it is under the cap.

Storage totals count each data segment and its index once, even when the
data filename itself ends in `.idx`. A refused Begin counts once per tap.
Repeated identical diagnostics can be suppressed without losing the count.

**Destination identity.** The first start of a recording creates its folder
when it is missing: the destination's folder for a single file, the
destination itself when it rotates (ADR-113). The first successful start
writes a `.wiredata-destination` marker with a unique identifier in the
recording folder. Recovery must match the identifier pinned for this run
and verify ownership of the current lock file. Recovery never creates a
missing directory or marker. A normal first open upgrades a legacy marker.
Automatic Resume requires the upgraded marker. Preserve the marker on the
original medium and never copy it to a replacement disk (ADR-117).

**Channel-name constraints.** Because the channel name appears in filenames,
`ChannelName` is validated **filesystem-safe** at configuration time (§71):
non-empty, no path separators or reserved characters, a bounded length, and not a
reserved device name (e.g. Windows `CON`, `PRN`, `COMx`). Invalid names are
**rejected** by validation, not silently sanitized.

Still deferred (Appendix A): filename templating beyond this scheme. Pruning old
recordings is left to the operator; status shows the recordings' total size and
free space so they know when (§56.2).

---

# Part XII — Export

## 60. Export Overview

_Deferred (Appendix A)._ Export — an on-demand Raw or Display export of retained
stream data, events, warnings and errors — was specified but never implemented.
Recording (§51) is the supported way to keep received data.

## 61. Export Sources

_Deferred with §60._

## 62. Export Types

_Deferred with §60._

## 63. Export Limits

_Deferred with §60._

## 64. Deferred Export Features

_Deferred with §60; see Appendix A._

---

# Part XIII — Configuration and Profiles

## 65. Configuration Overview

Configuration consists of user-defined settings that determine Listener behavior.

Configuration shall be separated from Runtime Objects.

## 66. Configuration Categories

Configuration categories:

- Channel Configuration
- Interface Configuration
- Display Configuration
- Recording Configuration
- Retention Configuration

## 67. Profile Model

A Profile is a persisted collection of Listener configuration settings.

A Profile represents a complete Listener workspace.

Profiles shall not contain Runtime Objects.

The GUI names the current profile under its channel list's header, or says
"(unsaved profile)" before the first Save, and adds a `*` while the workspace
has **unsaved changes**: while a Save would write something other than the
profile as last loaded or saved. That is each Channel's applied settings, in
order, and the channels kept aside because they could not load (§71); an edit
not yet applied is not one, as Save does not write it. A change undone by
hand is no longer unsaved. After New, and at launch, the empty workspace has
none. New asks before it removes the Channels only when there are unsaved
changes.

## 68. Profile Contents

Profiles may contain:

- Serial Channel configuration
- UDP Channel configuration
- Display configuration
- Recording configuration
- Retention configuration
- Find/trigger rules (§50.2)

## 69. Profiles Exclude

Profiles shall not contain:

- Active connections
- Display History (stream scrollback)
- Active Recordings
- Channel Start/Stop state
- Recording Enabled/Faulted runtime state

## 70. Profile Load Behavior

The GUI shall change the Save target and recent list only after a successful
Load, Resume or Save. New clears the target on completion. Refuse overlapping
profile changes while a request is pending (ADR-115).

Loading a Profile shall:

- Restore configured Channels.
- Restore display configuration.
- Restore recording configuration.
- Restore find/trigger rules.

Loading a Profile shall not:

- Start Channels.
- Open interfaces.
- Begin recording.
- Restore runtime state.

All Channels shall restore in Stopped state.

Recording shall restore as Disabled.

**Resume on launch (GUI, ADR-045)** is separate from loading, and the user
registers it. One profile at a time can be registered, in application state
rather than in the profile.

- On launch, if the registered profile has moved or is invalid, or a recording
  destination lacks a valid marker (§59), nothing starts and the GUI says why.
  This covers normalized startup destinations and enabled Begin rules for
  Raw, Display and Both, including Idle. Check identities again after the
  countdown, before opening the interface and when opening recordings.
- Otherwise a 10-second "Resuming <profile> in 10 s — Cancel" countdown runs
  before any port opens.
- The GUI then loads the profile, starts every Channel, begins each recording
  whose `enabled` flag is set (§79), and shows "Resumed automatically at 08:14".

- When a startup check or resume cannot be queued, the GUI explains the
  refusal. Open the profile manually to retry. Replacing the workspace
  cancels the pending resume. A late check cannot revive it.

## 71. Configuration Validation

Profile loading shall validate configuration without Starting Channels.

Invalid configuration in one Channel shall not prevent loading valid Channels.

Examples:

```text
GPS Receiver       Invalid: COM4 missing
AIS Receiver       Valid
UDP Feed           Valid
```

Resources that cannot be validated until Start shall be validated during Start.

**Strict parsing (ADR-048, ADR-088).** An unknown key is never taken as a
default: a misspelled key would otherwise silently become one, which an
unattended run would carry unseen. Inside a Channel, it keeps that Channel from
loading, and the reason names the key and where it is; the other Channels
load. Anywhere else, and for a missing `schema_version`, it is a parse error:
the profile does not load, and the message names the key and its line (for a
missing version, "add `schema_version = 3`").

**One check (ADR-088).** Every way a Channel's configuration enters the
runtime, whether a profile load, the GUI's commit, a live edit or the CLI's
flags, goes through the same check, which applies the profile's defaults and
every rule of this section. The runtime keeps only configurations that passed
it. A live edit changes a copy, which is checked whole and stored only if it
passes, so two valid edits cannot combine into an invalid Channel. The GUI's
commit is checked before anything is queued: one that fails changes nothing,
and its reasons are shown on the Channel. Save therefore writes only Channels
that passed, and those it kept (below).

**Refused values are outlined (ADR-103).** In the GUI's Channel editor, a box
is outlined whenever the value in it would be refused, except while it has the
keyboard cursor. The outline comes from the same check, run on the edited
settings whenever they change, together with a name another Channel has and a
port not yet chosen, which Start refuses. It is the outline both apps share:
a thin line in the fault colour, a little heavier than a box's border, over a
tinted fill, with the check's words in the box's hover. A drop-down gets the outline without the fill. Two
overlapping Record triggers outline both patterns. A problem with no box in
the editor, such as a kind that does not match the interface, a Channel that
cannot be read or too many rules, is given only where the refusal is.

**Channels that could not load (ADR-088).** A Channel that cannot be read is
kept exactly as the profile wrote it; one that reads but fails the check is kept
with the same settings, written out in full. Each is kept with the reason. The GUI lists it as "could not load", with the reason, and
Save writes it back unchanged, after the other Channels, until it is corrected
in the file and loaded again, or removed. The CLI counts it in the run (§3.1).

**Limits (ADR-048).** Validation shall reject a value outside these limits, and
the runtime's constructors shall enforce the same limits:

| Setting | Limit |
|---|---|
| Scrollback (`byte_limit`) | ≤ 16 MiB per Channel |
| Diagnostics (each of `event_limit`, `warning_limit`, `error_limit`) | ≤ 2,000 |
| Match pattern | ≤ 256 bytes |
| Match rules | ≤ 64 per Channel |
| Actions on one match rule | ≤ 16 |
| Mark `separator` | ≤ 256 bytes |
| Match rule name | ≤ 128 bytes |
| `Idle` timeout | 0.1 s to one day |
| Font size | 6 to 72 points |
| Recording `size_cap` | ≥ 64 MiB (§59) |

Address settings are read by one parser, which the transport uses too: IPv4, or
IPv6 with or without brackets (`::`, `[::]`). A multicast group must be a
multicast address, and a multicast interface an IPv4 address. A recording
destination is kept without surrounding whitespace. A UDP port of 0 is valid
configuration: it is a Channel whose port has not been chosen. Neither the GUI
nor a CLI run starts it (§3.1).

Validation shall reject Record triggers that would record different bytes
depending on how the data arrived (ADR-064): a Stop pattern whose match can end
inside a match of a Begin pattern, after its first byte and before its last,
where both drive the same recording. The error names both rules.

Validation shall also reject a `ChannelName` that is not **filesystem-safe**
(§59), because the name is used to generate recording filenames: a name is rejected
if it is empty, contains path separators or reserved characters, exceeds a bounded
length, or is a reserved device name (e.g. Windows `CON`, `PRN`, `COMx`). Names are
rejected, not silently sanitized.

Validation shall also reject a `ChannelName` that **duplicates** another Channel's
name in the same workspace (§6, ADR-014): names must be unique because they generate
recording filenames (§59). Names that differ only in letter case, Unicode's
included, are duplicates, as they are one file on NTFS and on case-insensitive
APFS. On profile load, a duplicate-named Channel is rejected
like any other invalid Channel (valid Channels still load). The GUI prevents
duplicates at add-channel and rename time.

---

# Part XIV — Configuration Schema

## 72. Recommended Rust Profile Structures

```rust
struct Profile {
    schema_version: u32,
    name: String,
    channels: Vec<ChannelConfig>,
    defaults: DefaultConfig,
}
```

```rust
struct ChannelConfig {
    id: Option<StableConfigId>,
    name: ChannelName,
    kind: ChannelKind,
    interface: InterfaceConfig,
    display: DisplayConfig,
    raw_recording: RawRecordingConfig,         // §79 (ADR-013) — verbatim .raw
    display_recording: DisplayRecordingConfig, // §79 (ADR-013) — rendered .disp
    retention: RetentionConfig,
    match_rules: Vec<MatchRule>,   // §50.2 find/triggers; default empty
    reconnect: ReconnectPolicy,    // §9.1; on by default (ADR-081)
}
```

The `extraction` and `decoder` fields are removed (there is no Message
Extraction or decoding); `schema_version` bumps for this breaking change (§72.1).

A Channel that names a TCP Listener (`kind = "TcpListener"` or `"TcpConnection"`,
or `interface.type = "TcpListener"`) is left out when the profile loads, with a
warning naming it (ADR-047).

### 72.1 Schema Version Compatibility

`schema_version` is a single monotonically increasing `u32`. Each binary knows
one current schema version. On load, Listener compares the profile's
`schema_version` against the version the running binary supports:

- **Equal** — load normally.
- **Profile older than the binary** — additive changes within the same supported
  schema load through `#[serde(default)]`; a breaking older schema is refused
  unless an explicit migration for that schema has been implemented.
- **Profile newer than the binary** — refuse to load and report the version
  mismatch.
- **No `schema_version`** — refuse to load, with "add `schema_version = 3`"
  (ADR-048).

Additive fields use `#[serde(default)]` so profiles missing newly added optional
fields load cleanly without a version bump. Unknown keys are refused (§71), so an
older binary refuses a newer file's added fields rather than ignoring them. The version increments only on a
breaking change that defaults alone cannot absorb; a version bump must also
define whether the older breaking schema is migrated or refused.

## 73. Interface Configuration

```rust
enum InterfaceConfig {
    Serial(SerialConfig),
    Udp(UdpConfig),
}
```

## 74. Serial Configuration

```rust
struct SerialConfig {
    port: String,
    baud_rate: u32,
    data_bits: DataBits,
    parity: Parity,
    stop_bits: StopBits,
    flow_control: FlowControl,
    rts: Option<bool>,
    dtr: Option<bool>,
}
```

## 75. UDP Configuration

```rust
struct UdpConfig {
    bind_address: String,
    port: u16,
    mode: UdpMode,
    multicast_group: Option<String>,
    multicast_interface: Option<String>, // NIC to join on (multi-homed hosts)
    recv_buffer_bytes: Option<usize>,    // SO_RCVBUF; 4 MiB when unset
    shared_port: bool,                   // §15 "Request shared port"; default false;
                                         //   broadcast/multicast only
}

enum UdpMode {
    Unicast,
    Broadcast,
    Multicast,
}
```

The OS may grant less receive buffer than requested (Linux caps it at
`net.core.rmem_max`), so status reports the size actually granted.

## 76. TCP Listener Configuration

Removed with TCP receive (ADR-047); deferred, Appendix A.

### 76.1 Network Live Adjustment (troubleshooting)

_Deferred (Appendix A)._ Live adjustment of the receive buffer and of multicast
membership, without a re-bind, was specified but never implemented. Every network
parameter, including the receive buffer (set at open, §75) and multicast group
and interface, changes through the §13 apply-pending coordinated restart.

## 77. Decoder Configuration

_Removed. There is no decoder (§29); `DecoderConfig` is gone._

## 78. Display Configuration

```rust
struct DisplayConfig {
    view: DisplayViewConfig,           // one per Channel (§48); a missing table
                                       //   is the default Raw / Utf8 / Glyph /
                                       //   NoWrap view (ADR-075)
}

struct DisplayViewConfig {
    mode: DisplayMode,                 // §42: Raw / Rendered / Hex
    encoding: DisplayEncoding,         // the view and the Display recording
                                       //   both decode with it (ADR-090)
    character_rendering: CharacterRendering,
    font: Option<String>,
    color_scheme: Option<String>,      // the scheme's name; read from the
                                       //   former foreground_color key too
    hex_grouping: HexGrouping,         // §45
}
```

The `source`, `timestamp`, `annotations`, and `subsample` fields are removed in
There is one source (the stream, §41), no per-Message annotations or
timestamps (§49), and no subsampling (§50.1).

## 79. Recording Configuration

Raw (§53) and Display (§54) recording are **independently configured** — they tap the
pipeline at different points (Raw the verbatim byte stream, Display the rendered view)
and were always separate (listener ADR-013). Each has its own destination and options,
so a Channel may run both at once to two different files.

```rust
struct RawRecordingConfig {            // §53 — the verbatim byte stream (.raw)
    enabled: bool,                     // begin at channel Start; the live Record
                                       //   toggle (§50.2, ADR-012) begins/stops at
                                       //   runtime whenever a destination is set
    destination: Option<PathBuf>,      // a file when rotation = None; a directory otherwise (§59)
    timestamp_enabled: bool,           // §57: sidecar index
    overwrite_policy: OverwritePolicy,
    file_rotation: FileRotationPolicy, // §59; default None
    size_cap: Option<u64>,             // §59 soft cap in bytes; None = 2 GiB; ≥ 64 MiB
}

struct DisplayRecordingConfig {        // §54 — the rendered view output (.disp)
    enabled: bool,
    destination: Option<PathBuf>,
    overwrite_policy: OverwritePolicy, // first successful open per destination per Start (§55)
    file_rotation: FileRotationPolicy, // §59; default None
    size_cap: Option<u64>,             // §59, as for Raw
    mark_gaps: bool,                   // §54; default true — a ‹GAP …› line
                                       //   where recording resumes after lost bytes
}                                      // no timestamp field — the only display
                                       //   timestamp is the per-match Mark (§50.2)
```

Each recording's queue to its recorder is bounded in bytes, 8 MiB, with a fixed
allowance per queued chunk, rather than a count of chunks (ADR-043).

The former single `RecordingConfig`/`RecordingMode` (Disabled/Raw/Display/Both) is
removed: the four modes are now two `enabled` bools, and "Both" is simply both enabled
to their own destinations. The `subsample` field is removed (§50.1); raw recording is
byte-exact-or-off. Splitting the config bumps `schema_version` to 3 (a clean break —
v1/v2 profiles are refused, ADR-013).

## 80. Retention Configuration

```rust
struct RetentionConfig {
    byte_limit: Option<usize>,     // stream scrollback in bytes (replaces message_limit)
    event_limit: Option<usize>,
    warning_limit: Option<usize>,
    error_limit: Option<usize>,
}
```

At least one applicable retention limit shall be enforced. Profile validation
(§71) shall reject any `RetentionConfig` in which all retention limits are unset
(every field is `None`), because that would leave retention unbounded.
Independently, the runtime shall apply a hard implementation backstop cap so that
bounded resource usage (§124) holds even if a configuration with all retention
limits unset reaches the runtime (e.g. via a hand-edited profile loaded under
§71's per-channel isolation). Each limit also has a maximum (§71).

## 80.1 Supporting Enumerations and Newtypes

Central types referenced by the configuration and data structures above:

```rust
pub enum DisplayEncoding {
    Ascii,
    Utf8,
    Utf16Le,
    Utf16Be,
    Latin1,
}

pub enum CharacterRendering {
    Native,
    Token,     // [CR] [LF] [TAB] [NUL] [SP]
    Glyph,     // ␍ ␊ ␉ ␀ ␠
    HexEscape, // <0D> <0A> <09> <00> <20>
}

pub enum WrappingMode {
    NoWrap,
    Wrap,
}

pub enum OverwritePolicy {
    Refuse,         // fail enable if the file exists (default; §121)
    Overwrite,      // truncate and replace
    AppendIfExists, // append to an existing file
}

pub enum DataBits { Five, Six, Seven, Eight }
pub enum Parity { None, Even, Odd, Mark, Space }
pub enum StopBits { One, OnePointFive, Two }
pub enum FlowControl { None, XonXoff, RtsCts }

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StableConfigId(uuid::Uuid);

// Profile-level defaults applied to channels that do not override them.
pub struct DefaultConfig {
    pub display: Option<DisplayConfig>,
    pub retention: Option<RetentionConfig>,
}

// (FileRotationPolicy §59, MatchRule/MatchCondition/MatchAction/RecordTarget/
//  RecordControl §50.2, and SerialControlLines §14.3 are defined in their body
//  sections.)

// §45; groups_per_line 0 = fit to the display width.
pub struct HexGrouping { pub bytes_per_group: u8, pub groups_per_line: u8 }

// §50.2 — compact local-time options; NMEA ZDA reuses include_millis only.
pub struct TimestampConfig { pub include_date: bool, pub include_millis: bool, pub include_timezone: bool }

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MatchRuleId(uuid::Uuid); // §50.2

pub struct ReconnectPolicy {        // §9.1; enabled defaults true; the pace is fixed (ADR-072)
    pub enabled: bool,
}
```

A profile's defaults are resolved once, at load, by one function that validation, the GUI loader and the CLI loader all use (ADR-067). Each Channel that leaves a setting unset takes the profile's default and from then on carries its own explicit value, so a GUI Save writes per-Channel values with an empty defaults section, and loading that file behaves the same. Retention is inherited whole when the Channel sets no limit at all; individual limits are never merged. Display is inherited when the Channel's display equals the built-in default, because display settings have no unset state, so a Channel cannot ask for the built-in display under a profile whose default differs.

---

# Part XV — Default Templates

## 81. Template Principles

Templates provide safe starting configurations.

Templates create valid, stopped Channel configurations.

Templates shall not automatically open interfaces.

## 82. Serial Template

Defaults:

```text
Kind: Serial
Name: Serial Channel
Baud Rate: 9600
Data Bits: 8
Parity: None
Stop Bits: 1
Flow Control: None
Recording: Disabled
Display: Raw + Hex
```

## 83. NMEA Serial Template

_Removed. There is no NMEA-specific template — NMEA arrives as ordinary stream bytes on a Serial channel (§33). Use the Serial template (§82); a common NMEA serial port is 4800 8N1._

## 84. UDP Template

Defaults:

```text
Kind: UDP
Name: UDP Channel
Bind Address: 0.0.0.0
Recording: Disabled
Display: Raw + Hex
```

## 85. TCP Listener Template

Removed with TCP receive (ADR-047); deferred, Appendix A.

---

# Part XVI — Retention and Memory Management

## 86. Retained Information

Listener may retain:

- Display History (stream scrollback)
- Stream Data
- Events
- Warnings
- Errors
- The newest completed-run summary for each configured Channel

Retention is runtime-only.

Retention shall not affect Recording.

## 87. Display History

Display History supports scrolling and review.

Display History is independent of Recording.

Display History shows each Mark (§50.2) beside its byte for as long as it
holds that byte, up to 4,096 Marks. The Marks travel with the bytes, so a
Channel selected late shows every Mark its bytes have.

## 88. Retention Limits

Retention shall be bounded.

Supported limits:

- Byte Count (stream scrollback)
- Event Count
- Warning Count
- Error Count

Each limit has a maximum (§71). A start fault identical to the newest retained
one — a reconnect loop retrying the same failure — updates that entry's count and
time instead of adding another.

Completed-run retention is exactly one self-contained summary per Channel. A newer
successful run completion replaces the older summary; a failed Start that never
opened a transport does not. The summary and its report text are runtime-only and are
never stored in a profile. Report formatting occurs only when the user chooses
**Copy summary** (§91.2).

Memory-based limits may be implementation-specific but are not primary user-facing limits.

## 89. Eviction

When retention limits are exceeded, oldest retained items shall be discarded first.

Eviction discards the oldest stream bytes; it never reorders the bytes that remain.

### 89.1 Diagnostics Across a Channel Restart

A Channel's retained **diagnostics** (Events/Warnings/Errors, §92–§94) persist across
that Channel's own stop→start **within a session**: a restarted Channel keeps the
previous run's diagnostics log rather than starting blank, so an operator can see what
happened before and after a restart in one timeline. The §88 per-severity limits still
bound the carried-forward log (oldest evicted, §89).

This applies to a start that **faults** too (e.g. a bind conflict that never runs a
pipeline): the fault is retained as an Error diagnostic and remains visible after a
later successful restart, alongside the Channel-Started/Stopped events.

A Channel's row counts something different: the diagnostics of each
severity recorded since a user last started the Channel, without the
limits, and without the earlier runs' entries the log keeps. An automatic
reconnect does not set it back to zero (ADR-105).

Retention remains **runtime-only** (§85): it is not persisted to disk and does not
survive closing the application. The stream **scrollback** is not carried across a
restart (a fresh run starts a new byte stream, §8.5).

## 90. Clearing Runtime Data

Users may clear retained runtime data.

Clearing retained data shall not affect:

- Recording files
- Channel configuration
- Profiles

---

# Part XVII — Status, Events, Warnings, and Errors

## 91. Status

Status describes current condition.

Times of day are the computer's local time unless they say UTC (ADR-063). A time
written to a file or a log carries its offset from UTC; a time shown only on
screen does not. The GUI shows a completed run's start and finish in local time,
and the copied report states them in UTC under keys that say so.

A Channel answers a status request within 300 ms. One that does not, such as a
Channel whose recording close is stuck on a removed disk, is shown with the last
status it gave in the current run, stamped with its current state, so one stuck
Channel never holds up the status of the others (ADR-062).

Every status answer says where its figures came from (ADR-068): measured for
this request, the Channel's last answer with its age, or an earlier run's
figures when the Channel has not answered in this run or its latest run ended
without a final answer. When the figures are not
from the latest request, the diagnostics card says so in a sentence, such as
"These figures were measured 12.0 s ago. The channel is not answering status
requests." The figures are shown as measured, not adjusted for their age. A
stopped or faulted Channel's timing window is called its final ten seconds only
when the figures are its exact final ones.

Examples:

- Stopped
- Starting
- Running
- Stopping
- Faulted
- Display Paused
- Recording Enabled
- Recording Faulted

### 91.1 Channel Activity and Liveness

Each Channel maintains a lightweight **activity monitor** of pure facts, updated
per received chunk and exposed in status/snapshot:

```rust
struct ChannelActivity {
    last_data_at: Option<Instant>,  // arrival of the last chunk/datagram; None until first data
    bytes_per_sec: f64,             // rolling
    total_bytes: u64,               // since Start (§25)
}
```

It answers "is data arriving?" at a glance (throughput, time-since-last-data, a
derived idle indicator). **Idle-ness is computed by each consumer against its own
threshold** — a display uses a UI threshold; a Match Rule's `Idle` condition (§50.2)
uses its own `timeout` — so there is one fact source and no competing definitions
of "idle". The monitor is bounded and shall not affect reception (§100, §124); it
is runtime-only and never persisted.

### 91.2 Timing and Transport Telemetry

Each Channel exposes bounded facts that describe where receive time and capacity were
spent without turning every chunk into an observer event:

- **Handoff:** post-read monotonic capture to pipeline entry, as cumulative and
  approximate recent-ten-second duration histograms.
- **Processing:** total synchronous `ChannelPipeline::ingest` duration, with matching
  cumulative and recent histograms. It includes accounting, activity/scrollback,
  match evaluation/actions, rendering/enqueue, and recorder-fault checks; it excludes
  asynchronous file writes and pending Record actions applied after ingest.
- **Chunk shape:** cumulative read count, size histogram, and monotonic inter-read-gap
  histogram. Chunk boundaries describe transport reads, never protocol messages.
- **Queues:** exact observed Transport→Pipeline and Raw-recorder high-water marks plus
  capacities. The Raw peak survives recorder retirement so Stop does not erase it.
- **Transport health:** completed Serial backpressure episode count/total/maximum plus
  any active episode's elapsed time, platform-explicit UDP kernel drop
  availability/count, and configured/observed arrival timestamp sources.
  On Linux the final count includes socket drops observed even while the
  notification queue was full. Kernel losses never reported to the socket
  remain outside this lower bound.

The internal dependency-free `wiredata-telemetry` crate owns only the fixed-bucket
duration histogram and the bounded ten-by-one-second recent-duration window engine.
Listener owns the measurement boundaries that feed those primitives and all
application-specific aggregates: byte and chunk-shape histograms, timer and transport
summaries, stats/snapshots, completed-run retention, and presentation. Duration and
byte percentiles are fixed-bucket estimates displayed as upper bounds. Recent windows
retain no raw samples and approximate, rather than exactly implement, a sliding cutoff.
Recording is constant-space and does not add per-chunk GUI events.

For each successfully opened Serial run, the blocking reader owns one authoritative
stall-state cell and the runtime holds a clone from which it derives live, stats, and
final snapshots directly. Completed episode count, total, and maximum include only
finalized episodes; current `active_for` elapsed time is separate. Episodes below the
warning threshold still contribute when they complete.

When a successfully opened Channel run ends, Listener retains one self-contained
summary with exact bytes/chunks, diagnostics counts, queue peaks, bounded timing,
transport health, wall-clock start/finish, monotonic elapsed duration,
end reason, and build/platform facts. A complete final snapshot after a normal Serial
retry-loop exit contains finalized, inactive stall totals. If a pipeline-task panic or
shutdown grace limit prevents the final snapshot, the summary is marked incomplete
rather than presenting zeroes as complete truth. ADR-034 does not change the existing
classification of transport task/thread panics. **Copy summary** creates a versioned
line-oriented clipboard report only on click. Process-unique run IDs prevent a late
predecessor completion from replacing a newer run.

## 92. Events

Events describe something that occurred.

Examples:

- Channel Started
- Channel Stopped
- Recording Enabled
- Recording Disabled
- Profile Loaded
- Profile Saved

## 93. Warnings

Warnings indicate conditions that may affect operation but do not prevent operation.

Examples:

- Queue overflow
- Display backpressure
- Connection rejected (max connections reached)

## 94. Errors

Errors indicate failure to complete an operation or continue normal operation.

Examples:

- COM port not found
- COM port access denied
- UDP bind failure
- Recording file creation failure

## 95. Error Categories

```rust
enum ErrorCategory {
    Configuration,
    Resource,
    Communication,
    Recording,
    Internal,
}
```

## 96. Failure Isolation

Failures shall be isolated to the smallest affected subsystem whenever practical.

Examples:

- Recording Failure faults Recording but does not stop Reception.
- One Channel failure does not stop other Channels.

---

# Part XVIII — Concurrency and Backpressure

## 97. Concurrency Overview

Listener shall support concurrent operation of multiple Channels.

Activity in one Channel shall not block operation of other Channels.

### 97.1 ADR-001 — Concurrency Model

Decision:

Listener uses a hybrid runtime model.

- Tokio coordinates runtime orchestration, command handling, cancellation,
  bounded queues, fan-out, async-native network I/O, and shutdown.
- Continuous blocking serial receive loops run on dedicated OS threads that own
  the underlying interface handle.
- `tokio::task::spawn_blocking` is reserved for bounded blocking operations that
  complete in finite time (interface open/close, file create, file flush, port
  enumeration). It shall not host continuous receive loops.
- Blocking Serial reader threads send into bounded `tokio::sync::mpsc` channels using
  `Sender::try_send`; on `Full`, they preserve the pending block and retry at a bounded
  cadence while observing cancellation.
- Transport abstractions are push-based. Data-bearing transports emit
  `ReceivedData`.

Consequences:

- A full Transport→Pipeline queue can stall the Serial reader during its bounded retry
  loop, which can cause UART/driver overrun. This is the mechanism behind
  "transport-specific loss" in §99 and shall be reported per §101.
- Because every fan-out consumer downstream of the pipeline is non-blocking (drop,
  evict, or fault), the pipeline never stalls on a slow consumer; the only
  condition that can stall the reader is the CPU failing to keep up with the line
  rate.
- Continuous blocking receive loops require a bounded read timeout (or handle
  close) so they can observe cancellation; shutdown does not rely on interrupting
  an in-progress blocking read (§111).
- Timing is chunk-granular, not true per-byte hardware timing (`ChunkTime`, §138).
  The monotonic anchor is always post-read; optional Linux UDP software metadata may
  supply only the wall-clock member. Recording timestamps derive from it (§26, §57).

### 97.2 Blocking-to-Async Handoff

Blocking producer threads shall hand received data to the async runtime using bounded
`tokio::sync::mpsc` channels. A Serial producer first uses `Sender::try_send`; on
`Full`, it retains that same `ReceivedData` as the pending block and retries at a
bounded cadence until the send succeeds, cancellation ends the run, or the receiver
closes. While the run continues, the loop shall not drop or reorder the pending block;
cancellation or receiver closure ends the run and the undelivered pending block cannot
be forwarded. This channel is the Transport→Pipeline queue and participates in the
§99 backpressure policy. Implementations shall not introduce an unbounded intermediate
queue between blocking transport threads and the async runtime.

## 98. Channel Isolation

Each Channel shall maintain independent:

- Reception
- Recording
- Retention (stream scrollback)
- Find / trigger state

## 99. Queue and Backpressure Matrix

| Queue | Bounded | Overflow Behavior |
|---|---:|---|
| Transport → Pipeline | Yes | Async transports await capacity; Serial uses `try_send` plus a bounded retry that preserves the pending block. This is the only edge permitted to stall the reader; transport-specific loss may occur, and its risk evidence is reported (§101). |
| Fan-out → Raw Recording | Yes | `try_send`; Raw Recording faults on full; never stalls reception |
| Fan-out → Display / scrollback | Yes | Drop oldest display items |
| Fan-out → Display Recording | Yes | `try_send`; Display Recording faults on full; never stalls reception |
| Fan-out → Find / Triggers | Yes | Bounded scan; never stalls reception |
| Diagnostics | Yes | Retained **per severity** (§88): each of Events/Warnings/Errors is count-bounded, oldest-within-severity evicted (§89) |

Only the Transport→Pipeline edge may exert backpressure on the reader. Every
other edge shall drop, evict, or fault — never stall acquisition.

The GUI's driver is one loop, and it waits on nothing without a limit
(ADR-069). A recording command or a serial control-line command that its
Channel does not take within 300 ms is given up, with the error "The Channel
did not take the command in time. The command was not sent, and it can be tried
again." Profile reads and writes run off the loop, one at a time in the order
asked for, and Shutdown does not wait for one. A round of status requests ends
after 600 ms, and the next round starts with the Channels the last did not
reach.

The window sends commands on two lanes. Stop, Stop all and Shutdown are never
refused: asking again replaces the earlier request, and the driver serves it
before any other command. The driver keeps a Stop only for a Channel it has
registered, and forgets it when the Channel is removed. The lane itself is
emptied each time the driver takes it, so it holds the ids the window sent
since the last take; the window sends only the ids of its own Channels.
Every other command waits in a bounded queue; a full queue refuses it, and
nothing about it happens.

Every command is numbered when it is sent. A Stop cancels the Starts sent
before it — queued, opening, or still in the queue — and only those: a Start
sent after it is admitted as usual, and can still be refused or fail. Each
cancelled Start is reported once as cancelled. A Start that also applies
settings still applies them. A reconnect attempt, which nobody asked for, is
dropped without a report.

Repeated Stops for one Channel are merged before the driver sees them, so the
window's asking again is never an error. This is apart from the runtime's
own rule (§9) that a second Stop of a Channel already Stopping is refused:
the driver never sends one.

Every ordinary command takes a result slot when it is sent, from a fixed
number shared by the window's commands (64, the size of the ordinary queue);
with none free it is refused as a full queue refuses it. A Stop, Stop all or
Shutdown takes none. Everything the command sets going — its steps, its
opens and drains, its profile file work and workspace changes — holds the
slot until all of it has ended, and, if the command reported anything, until
the window has read its last report. So the reports the window has not read
come from at most that many commands, and each command reports a bounded
amount: one or two for most, a few per Channel for a profile load. A failure
of work no command owns, such as a Stop's, is kept only as the newest for
its Channel.

Start all is one command with one slot, however many Channels it names. Each
Channel it names ends exactly one way — started, failed (its settings were
refused, could not be applied, or its start was refused or failed), or
cancelled by a Stop — and the window gets one report for the whole command,
in the order the Channels were named, a Channel named twice reported twice.
A cancelled member is not also reported as a cancelled Start. The window
shows a failed member's reason on its Channel, as for a single Start. Slots
bound commands, not the size of one: a Start all naming more Channels makes
a longer report.

The driver sends the GUI two kinds of update (ADR-066). Periodic ones (snapshots, statistics, stream deltas, control lines, and every runtime event) go through a bounded queue, in the order they happened, and are dropped when it is full, since the next poll repeats the state they carry. Results of user actions and profile loads (a Channel added, removed, renamed or reconfigured; profile results; errors) go through a reliable lane and are never dropped; the result slots above bound it. The GUI applies every waiting result before any periodic update.

The runtime records exact observed high-water marks for the Transport→Pipeline and
Raw-recorder queues, including capacity (§91.2). Reading these scalar counters does
not alter queue behavior. A retired Raw recorder leaves its peak behind for the
completed run rather than erasing the evidence during teardown.

### 99.1 Queue Topology

```text
transport reader
  │  [bounded transport→pipeline queue; async send or Serial try_send + bounded retry]
  │  [the only edge that may stall the reader]
  ▼
pipeline (per channel)
  │
  ▼
fan-out (non-blocking)
  ├─ raw recorder queue        [bounded; try_send — fault on full; never stalls]
  ├─ display / scrollback      [bounded; drop oldest]
  ├─ display recorder queue    [bounded; try_send — fault on full]
  ├─ find / triggers           [bounded scan]
  └─ diagnostics log           [per-severity count-bounded; oldest-within-severity evicted]
```

The transport→pipeline queue is the only edge permitted to block or stall the
reader; every fan-out consumer uses non-blocking enqueue and drops or faults rather
than stalling acquisition.

Chunk payloads shall be shared between branches using `Arc`-backed storage rather
than copied per consumer.

## 100. Reception Priority

Reception shall have highest priority.

Display lag shall not block Reception.

## 101. Data Loss Reporting

When Listener discards data due to overflow, it shall report:

- Channel Name
- Time
- Overflow Type
- Estimated Data Loss where practical

Listener shall report detectable data loss. Linux UDP uses the socket's cumulative
`SO_RXQ_OVFL` ancillary counter when available. Other platforms expose the counter as
unsupported, not zero; Listener does not infer a per-socket count from host-wide
statistics.

The count reaches the event log as well as the diagnostics panel (ADR-111). The first
rise is a warning at once; later rises are counted, and a warning at most once every
5 minutes gives the count since the last one; the stop writes what is left. The count is
a lower bound: Linux reports drops with the next datagram, so the last of a run may go
uncounted. A Channel on a system that cannot count them says so once a run. The CLI
summary gives each Channel's total over all its runs, or says the system cannot count
them. Neither changes the exit code: like a recording gap that closed, the loss is past.

Serial cannot know the byte count lost by an adapter or driver overrun. Each
successfully opened Serial run therefore owns one reader-maintained authoritative
stall-state cell. The reader opens an episode immediately when a received block first
finds the Transport→Pipeline queue full. It preserves that block through the bounded
retry loop and completes the episode exactly once when a retry succeeds, cancellation
ends the run, or the pipeline receiver closes.

The cell records completed episode count, completed total, completed maximum, and the
active episode's monotonic start separately. Runtime live, stats, and final snapshots
read the cell directly: cumulative fields include completed episodes only, while
`active_for` reports current elapsed time. Completion folds that duration into the
cumulative fields once. This accounting starts at the first `Full`, so episodes below
the warning threshold are still counted.

At ADR-007's established threshold, the reader makes at most one best-effort
`ReceptionStalled` notice attempt before its next retry, including a retry that
succeeds. If that transport notice is dropped, its warning diagnostic and runtime
event are omitted; if the notice arrives but runtime event delivery is full, only the
event is omitted. These advisory omissions cannot change the authoritative metrics.
The measurements provide risk context but do not guarantee detection or quantify lost
bytes.

When an episode that reached the threshold ends because a retry succeeds, the reader
makes one best-effort `ReceptionResumed` notice attempt carrying the episode's full
length. An episode ended by cancellation, or by the pipeline receiver closing, sends
none. The notice is advisory in the same way: if it is dropped, its warning
diagnostic and runtime event are omitted and no metric changes.

---

# Part XIX — Processing Pipeline and Ownership

## 102. Processing Pipeline

All Channels share one stream pipeline. UDP datagrams and serial byte chunks differ only in how the transport reads them; both become `ReceivedData` (§138):

```text
Receive Bytes (chunk / datagram)
  ↓
Activity / liveness (byte count, last-data time)
  ↓
Fan-out (non-blocking, §99–100)
  ├─ Raw Recording (optional, byte-exact tap)
  ├─ Stream scrollback (display history)
  ├─ Display + Display Recording (rendered)
  ├─ Find / Triggers (BytePattern scan, Idle)
  └─ Diagnostics
```

There is no extraction, metadata, or decoding stage. The only edge that may backpressure the reader is the bounded transport→pipeline queue (§99); every fan-out consumer is non-blocking and may drop or fault rather than stall reception (§100).

The pipeline records one total synchronous ingest duration around the stages above,
plus post-read-to-entry handoff delay, cumulative chunk shape, and queue high-water
marks (§91.2). It does not place separate clock reads around each minor stage unless
the aggregate later demonstrates a need. Histogram updates are fixed-memory and no
per-chunk timing event is emitted. `wiredata-telemetry` supplies only the bounded
duration histogram and recent-window primitives; these measurement boundaries and the
enclosing Listener stats, snapshot, and completed-run report types remain local.

## 103. Ownership Principle

Each stage owns only the state it creates. A received chunk is immutable once read; consumers share it without copying:

```rust
Arc<ReceivedData>
```

## 104. Transport Ownership

Transport owns:

- Serial handles
- UDP sockets
- Transport receive buffers
- The per-open Serial stall-state cell and its episode begin/complete boundaries

Transport outputs `ReceivedData` (defined in §138). Each chunk carries its
payload and a `ChunkTime` capture (monotonic + wall clock) taken when the chunk
was read. Runtime may hold a read-only clone of the Serial stall-state cell to derive
snapshots; production mutation remains owned by the blocking reader. Synchronization
shall preserve the measured values if its lock is poisoned and shall never remain
held across transport I/O, retry sleep, or queue waiting.

## 105. Extractor Ownership

_Removed. There is no extractor (§20)._

## 106. Liveness Ownership

The activity/liveness stage owns the per-Channel byte counter and last-data time (§25, §166). It derives rolling throughput and the idle signal used by `Idle` Find rules (§50.2). It creates no Message objects — there are none.

## 107. Decoder Ownership

_Removed. There is no decoder (§29)._

## 108. Fan-Out Ownership

Fan-out distributes each immutable received chunk to independent consumers (recording, display/scrollback, find/triggers, diagnostics). No consumer owns the pipeline.

---

# Part XX — Async Shutdown Model

## 109. Shutdown Principle

Shutdown shall be explicit, ordered, cooperative, and graceful whenever possible.

Priorities:

1. Stop receiving new data.
2. Preserve already received data.
3. Flush recording output.
4. Terminate tasks cleanly.
5. Report incomplete shutdown when necessary.

## 110. Channel Stop Sequence

```text
Stop requested
  ↓
Stop transport reception
  ↓
Close interface/socket
  ↓
Finish processing queued accepted data
  ↓
Flush recording output
  ↓
Terminate channel tasks
  ↓
Enter Stopped state
```

A Stop is admitted at once. Its drain starts then, and the runtime keeps its
outcome, so a caller that stops waiting, or drops what it waited with, loses
nothing: the Stop lands at the runtime's next call.

Every wait inside one Stop shares one deadline, 3 s from admission; a nested
wait never starts a fresh grace. At the deadline the Stop lands Stopped as
incomplete (§113) if anything it waited for is still running.

A Stop during Starting withdraws the open. If the open returns and what it
opened is closed before the deadline, the Stop is complete; otherwise it is
incomplete.

### 110.1 Blocked Work

A blocked OS call cannot be cancelled. A Stop can end the *wait* at its
deadline, but the call goes on until it returns, and whatever it holds stays
held. So what bounds that work follows the work, not the caller that asked
for it.

**A reservation per run.** Starting a Channel reserves, all at once, a fixed
number of units from one process-wide total of 256: 4 for a serial Channel
(its open and then its receive thread, its Raw recording, its Display
recording, and its destination checks) and 3 for a UDP Channel, whose
receive is not blocking. A start that would not fit is refused before
anything is opened, with the reason. Nothing waits for units, and nothing
else takes them: a Stop takes none, so it is never refused. 256 units allow
64 serial or 85 UDP Channels at once.

Each of those parts runs one blocking call at a time, so a run's blocking
work never exceeds its units. Every call, thread and close holds the run, and
its units return only when the last of them has ended: a Stop that gave up
at its deadline, removing the Channel, or adding it again returns nothing
early. Work stuck on a device or drive that stopped answering keeps its
units taken, and further starts are refused once the total is reached, not
piled up as threads.

**A claim.** A run holds its Channel and its physical resource — the serial
port, or the UDP address and port unless both binds share it (§75) — for as
long as its work lasts: from the open, through running, until its last call
has ended. A second Channel asking for the same port or address while it is
held is refused as still held, by Listener rather than by the operating
system. An automatic reconnect takes over the claim of the run it replaces
(§9.1).

**Closing.** Closing a file, the recording's lock file or a serial port can
block too, so it is part of the run's work: it happens on the part of the
run the handle belongs to, after the call in progress there, or on a thread
of its own that holds that part, never on whatever thread let the handle
go. It needs no running task, so a handle let go during shutdown is still
closed this way. If the closer thread cannot be created, the close runs on
the caller and logs the failure, still holding its lane and reservation.

**The recording's lock.** A recorder file call holds its recording's
destination lock until it returns, so a new recording cannot take the lock
while a write started for an earlier one is still running. A recording
reports that it has finished only once its files, its lock file included,
are closed, so a recording begun next on the same destination can take the
lock.

**Destination checks (§56.2).** One check runs at a time per Channel, for
both recordings. A check due while another is still running is skipped,
not queued; the next one tries again.

## 111. Cancellation

Cancellation shall be cooperative.

Abrupt task termination should be reserved for unrecoverable shutdown failure.

A blocking receive loop on a dedicated OS thread (ADR-001, §97.1) cannot poll a
cancellation token while parked in a blocking read. Such loops shall use a
bounded read timeout (and/or handle close) so they periodically return to observe
cancellation; shutdown shall not rely on interrupting an in-progress blocking
read.

## 112. Partial Data During Shutdown

_There are no Messages, so nothing is "partial." At shutdown, in-flight stream bytes already accepted by a recorder are flushed (§56); transports then close (§110). Bytes still in transit may be discarded._

## 113. Application Exit

Application exit shall perform Stop on all Starting, Running and Faulted
Channels, and wait for Stops already under way. All of it shares one deadline.

Each Channel shall shut down independently.

Shutdown is bounded by a grace period. A blocked file operation cannot be
cancelled, so a finalization that has not finished when the grace expires is
abandoned: it is logged as "finalization incomplete" (§118), the CLI exits with
code 4 (§3.1), and the runtime shuts down within a time limit so a stuck thread
cannot keep the process alive (ADR-043).

A Stop earlier in the session that was incomplete still counts at exit, even
though its Channel stopped long before: the end of those recordings may be
missing.

A Channel that faults finalizes its recordings under the same grace period, from
the moment of the fault, and logs "finalization incomplete" the same way if it
expires (ADR-062).

The run summary records whether finalization completed separately from whether
a final snapshot exists. Finalization is complete only when the Channel confirmed
its close, or never had a pipeline to close; a pipeline that failed first counts
as incomplete. The copied report has the key `finalization_complete`,
and the GUI's last-run summary says "The end of the recordings may be missing,
because the channel did not finish closing them in time." when it did not.

---

# Part XXI — Logging and Diagnostics

## 114. Logging Purpose

Diagnostic logging is for:

- Troubleshooting
- Operational review
- Debugging
- Failure diagnosis

Diagnostic logging is not Channel Recording.

## 115. Logging Levels

```rust
enum LogLevel {
    Error,
    Warning,
    Info,
    Debug,
    Trace,
}
```

Trace logging may generate high data volumes.

## 116. Log Independence

Diagnostic logging shall not modify:

- Messages
- Recordings
- Display contents
- Metadata

## 117. Logging Failures

Failure of diagnostic logging shall not terminate Listener operation whenever practical.

## 118. Persistent Diagnostic Logs

Every diagnostic (§92–§94) is also written to a persistent event log (ADR-044),
by both the CLI and the GUI:

- One file per local day, under the platform's local-data directory in
  `listener/logs`. The CLI prints the folder at start.
- Each line names the Channel, and carries its UUID as a stable field.
- Writing happens on a dedicated worker behind a bounded, non-blocking handoff
  (the shared `wiredata-log` crate), so a slow disk never stalls the runtime.
  Lines lost to a full handoff are counted, and a gap line records the loss.
- A log file that cannot be opened or written is reported as a visible fault
  (§117: logging failure does not stop Listener). Listener opens it again about
  once a minute until that succeeds. The fault is reported once, not at each
  attempt; the recovery is reported once, and a line in the recovered log says
  how long entries are missing.
- Log files are kept: Listener never deletes one. Old files stay until an
  operator removes them (talker ADR-069).
- A start fault that keeps repeating, as a reconnect retries it, is written when
  it first happens and then at most once every 10 minutes, with how many times
  it failed meanwhile. A different fault is written at once, and a start that
  works makes the next fault news again.
- The log is flushed at shutdown. The CLI waits for that at most 2 s (talker
  ADR-061). A worker stuck on a drive or share that stopped answering is left
  behind, and a closing WARNING says the last lines of the log may be missing,
  or that the last write failed, with the error. The exit code is unchanged.

---

# Part XXII — Security and Robustness

## 119. Malformed Input

Malformed input shall not crash Listener.

Examples:

- Invalid UTF-8
- Invalid UTF-16
- Invalid NMEA sentence
- Invalid checksum field
- Unexpected binary data
- Oversized messages

## 120. Unsafe Input Assumption

All received data is untrusted.

Received data shall not be executed, interpreted as commands, or used to alter Listener configuration.

## 121. File Safety

Listener shall avoid accidental data loss when writing files.

Default behavior shall avoid overwriting existing files without explicit user confirmation or configured overwrite policy.

**No two recordings to one file (ADR-014).** A recording destination shall not be
written by more than one recording at a time. Two concurrent live writers would
interleave and corrupt a capture — a failure the `OverwritePolicy` does not prevent
(it only guards a *pre-existing* file). This is enforced in two layers: (1) unique
Channel Names (§6, §71) make the rotating-filename collision impossible by
construction; (2) an OS **advisory exclusive lock** held for the recording's lifetime
is the race-free enforcement point — it catches two Channels here *and* a second
`listener` process, and a lock conflict is surfaced as a *recording* fault that leaves
the Channel Running (reception continues; recording stays off). On a local filesystem
this is robust on Windows, macOS, and Linux. Residual gaps (identical on every OS): an
unrelated external program that writes without locking is not blocked on Unix (advisory
locks), and advisory locks over a network filesystem are unreliable.

**The lock is a file of its own.** A recording to one file locks `<file>.lock`
beside it, so `GPS.raw` has `GPS.raw.lock`; a rotating recording locks
`<channel>.raw.lock` or `<channel>.disp.lock` in its folder. These allocation locks last
for the recording. Each selected segment also holds `<segment>.lock` and Raw
reserves `<segment>.idx.lock` even with timestamps off. Reuse an identical
allocation lock. Locks cover outstanding I/O. Reject ambiguous leaf aliases
including symbolic and hard links (ADR-114). Each empty lock stays after recording
stops: deleting it on release could let two recorders write at once, since on
Unix a deleted file can stay locked. It may be deleted only while no Listener is
running.

## 122. Privileged Resources

If an operation requires elevated privileges, Listener shall report the requirement clearly.

Examples:

- Binding privileged network ports
- Accessing restricted serial devices
- Writing to protected directories

---

# Part XXIII — Performance and Determinism

## 123. Long-Duration Operation

Listener shall support extended continuous operation without requiring periodic application restart.

## 124. Bounded Resource Usage

Listener shall avoid unbounded growth of:

- Memory
- Queues
- Retained history
- Runtime metadata
- Internal buffers

The worst case is about 50 MiB per Channel (ADR-048): a 16 MiB receive queue, two
8 MiB recording queues, 16 MiB of scrollback and about 2 MiB of diagnostics —
about 800 MiB at 16 Channels. Socket receive buffers are kernel memory, counted
separately. Runtime capacities are a validated type with a fallible constructor,
so the runtime never trusts an unchecked capacity.

## 125. Deterministic Ordering

Stream bytes within a Channel shall preserve receive order.

Listener shall not reorder received data within a Channel.

If wall-clock timestamps are equal, the monotonic capture order (§133) determines ordering.

## 126. Undefined Timing Guarantees

Listener does not guarantee:

- Real-time scheduling
- Hard real-time latency
- Deterministic OS scheduling
- Deterministic network latency

Listener is a monitoring and analysis tool, not a hard real-time control system.
Idle rules wait on exact monotonic deadlines, but a wake still depends on the OS
timer tick, executor load and scheduling.
Software receive timestamps likewise do not establish hardware or per-byte wire time.

---

# Part XXIV — Rust Implementation Architecture

## 127. Crate Layout (resolved — single crate, modular internals)

**Decision (OQ-L1):** `Listener` ships as a **single `listener` crate** inside the
shared workspace, not the multi-crate split this section originally proposed. The
twelve `listener-*` names below are realized as **modules** under `src/`, not as
separate member crates. The module boundaries and dependency direction are exactly
those described in §128; only the packaging is collapsed. A crate split remains
available later (extract a module into a `listener-*` member crate when an external
consumer or a compile-time concern justifies it) without disturbing the module API.

This also corrects the original sketch, which nested `nmea0183/` inside `listener`.
In this workspace `nmea0183` is a **top-level sibling crate**, shared with `talker`.
ADR-010 removed Listener's decoder and its original dependency. ADR-025 adds a narrowly
scoped construction-only dependency for ZDA Mark presentation text (ADR-025); it does
not restore decoding (§29).

The sibling internal crates stay narrow: `wiredata-ui` owns shared egui-only chrome
(ADR-019), `wiredata-timing` owns the refcounted Windows timer-resolution mechanism
(ADR-030), and the dependency-free `wiredata-telemetry` owns the fixed duration
histogram plus bounded recent-window engine (ADR-032). Listener's GUI layouts and view
models, deadline policy, telemetry measurement boundaries and application aggregates,
configuration, and runtime remain in the `listener` crate.

```text
wiredata/                    # workspace root
  Cargo.toml                 # workspace manifest
  nmea0183/                  # sibling crate (shared with talker)
  talker/                    # sibling crate
  listener/
    Cargo.toml
    docs/                    # spec, ADR, TODO
    src/
      main.rs                # thin shim: dispatch to CLI or GUI
      lib.rs                 # declares + re-exports the modules below
      core/                  # → listener-core
      transport/             # → listener-transport
      display/               # → listener-display
      record/                # → listener-record
      retention/             # → listener-retention
      config/                # → listener-config
      diagnostics/           # → listener-diagnostics
      runtime/               # → listener-runtime
      cli/                   # → listener-cli (presentation only)
      gui/                   # → listener-gui (presentation only)
  wiredata-ui/               # shared egui-only chrome
  wiredata-timing/           # shared process timer-resolution mechanism
  wiredata-telemetry/        # shared dependency-free duration primitives
```

The `lib.rs` + thin-`main.rs` shape matches `talker`'s convention (talker ADR-014):
core logic lives in modules that are unit-testable through the library crate, and the
binary only dispatches.

## 128. Module Responsibilities

The boundaries below are normative regardless of whether each lives in its own crate
(future) or as a module (current, per §127). Each heading names the conceptual unit
(`listener-*`) and its current module path.

### listener-core  (`src/core/`)

Owns:

- Common types
- `ChunkTime`
- Channel IDs
- State enums
- Shared errors

Avoids:

- IO
- UI
- Async runtime coupling where practical

### listener-transport  (`src/transport/`)

Owns:

- Serial transport
- UDP transport
- `ReceivedData`
- Per-open Serial stall state and reader-side episode measurement boundaries

Does not know about:

- Display
- Recording format

### listener-extract — removed

There is no extraction module; received bytes are a verbatim stream (§20).

### listener-decode — removed

There is no decoder module. The `nmea0183` dependency is construction-only for ZDA
Mark presentation text and never receives stream bytes (§29, ADR-025).

### listener-display  (`src/display/`)

Owns:

- Raw rendering
- Rendered rendering
- Hex rendering
- Character rendering
- Wrapping

### listener-record  (`src/record/`)

Owns:

- Raw recording
- Display recording
- File lifecycle
- Flush behavior

### listener-retention  (`src/retention/`)

Owns:

- Bounded history
- Eviction policies
- Retained display/message/event data

### listener-config  (`src/config/`)

Owns:

- Profile schema
- Configuration load/save
- Validation
- Templates

### listener-diagnostics  (`src/diagnostics/`)

Owns:

- Events
- Warnings
- Errors
- Diagnostic logging

### listener-runtime  (`src/runtime/`)

Owns orchestration:

- Channel lifecycle
- Task spawning
- Queue wiring
- Shutdown
- Fan-out
- Backpressure policy
- Application-specific telemetry aggregates, pipeline/timer measurement boundaries,
  snapshots of transport-owned scalar state, and completed-run summaries

It uses `wiredata-telemetry` only for the fixed duration histogram and bounded recent-
window engine, and `wiredata-timing` only for process timer-resolution mechanics.
Runtime policy and schemas stay local.

### listener-cli and listener-gui  (`src/cli/`, `src/gui/`)

Presentation layers only.

They issue commands and observe runtime state.

They do not implement core behavior. Shared egui-only chrome comes from
`wiredata-ui`; Listener-specific layouts and view models remain here.

---

# Part XXV — Recommended Rust Data Structures

## 129. Channel Identity

```rust
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ChannelId(uuid::Uuid);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelName(String);
```

## 130. Channel Kind and States

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKind {
    Serial,
    Udp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelState {
    Stopped,
    Starting,
    Running,
    Stopping,
    Faulted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayState {
    Active,
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingState {
    Disabled,
    Enabled,
    Faulted,
}
```

## 131. Message

_Removed. There are no Messages; received data is a verbatim stream (§17–18)._

## 132. Message Metadata

_Removed (see §131)._

## 133. Timestamp

Internal timing uses one model, not strings: a monotonic `Instant` for ordering,
elapsed measurements, and the §125 tie-break, plus a wall-clock `SystemTime` for
display. The unit is the per-chunk `ChunkTime` (§138). Its monotonic point is always
captured immediately post-read. Its wall clock is normally captured at the same
boundary, but optional Linux UDP `SO_TIMESTAMPNS` metadata may replace that member
only; an explicit source enum records which boundary supplied it. The raw recording
timestamp sidecar (§57), inline Mark annotations (§50.2), and the activity monitor
(§166) all derive from this model. Formatting happens at the Mark/rendering boundary,
not in stored state.

The only display timestamp is the per-match **Mark** annotation (§50.2). `Plain` is formatted in **local** time by a toggleable `TimestampConfig` (mirroring talker's): time-of-day is always shown; date, milliseconds, and local UTC offset are independently toggleable. `NmeaZda` carries UTC time/date plus local-zone fields and uses only the millisecond toggle.

```rust
// Compact local-time options for a Mark (§50.2); ZDA reads include_millis only.
pub struct TimestampConfig { pub include_date: bool, pub include_millis: bool, pub include_timezone: bool }
```

Timestamp *resolution* is a display/storage precision choice, not an accuracy
guarantee. Post-read times carry OS scheduling and driver-buffering jitter that may
exceed the displayed resolution. Linux software UDP timestamps move the wall-clock
capture into the receive path but remain datagram-granular and are not hardware time.

## 134. Protocol Metadata

_Removed. There is no decoder to produce protocol metadata (§29)._

## 135. Integrity Metadata

_Removed (see §28, §134)._

## 136. Runtime Commands

Commands flow UI → runtime as direct `Listener` async method calls — there is no
`RuntimeCommand` enum (listener ADR-012). The orchestrator exposes one method per
operation: `start` / `stop` / `apply_pending` (§13), `enable_recording` /
`disable_recording`, `pause_display` / `resume_display` (§11), and the live
controls `set_rts` / `set_dtr` (§14.3). Match-rule commands (`SetMatchRuleEnabled`,
`MarkNow`, §50.2) would land as further methods plus an internal command channel
into the per-Channel pipeline (deferred, ADR-008), as would network live adjustment
(§76.1, Appendix A).

The GUI's `UiCommand` (`gui::bridge`) is the on-the-wire command form across the
App↔driver channel; the driver translates each into the matching `Listener` call
(ADR-008). It is richer than the orchestrator API where the GUI needs it
(`AddChannel`, `RemoveChannel`, `Rename`, `Reconfigure`, `Select`, profile save/load).

## 137. Runtime Events

```rust
#[non_exhaustive]
pub enum RuntimeEvent {
    ChannelStarted(ChannelId),
    ChannelStopped(ChannelId),
    ChannelFaulted(ChannelId),
    RecordingFaulted(ChannelId, RecordingTap),
    RecordingStarted(ChannelId, RecordingTap), // one recording lane began OK (§50.2); clears that lane's prior fault
    WarningRaised(ChannelId),
    // Live-adjustment additions
    ReceptionStalled(ChannelId, Duration),    // §101/ADR-007: dedicated, replaces the WarningRaised overload
    ReceptionResumed(ChannelId, Duration),    // §101: a stall that raised ReceptionStalled ended; its full length
    ControlLinesChanged(ChannelId),           // §14.3: input CTS/DSR/DCD/RI changed — poll snapshot for detail
    MatchTriggered(ChannelId, MatchRuleId),   // §50.2: a rule fired (Notify/Mark observable here)
    ChannelReconnecting(ChannelId, u32 /*attempt*/), // §9.1
    ChannelReconnected(ChannelId),
}
```

`ReceptionStalled` is advisory rather than authoritative state. The Serial reader
makes at most one best-effort transport-notice attempt for a threshold-reaching
episode. If that notice is dropped, neither its retained warning diagnostic nor this
runtime event is created; if only event delivery is full, the diagnostic remains but
the event is omitted. Observers shall poll the Channel snapshot for completed stall
aggregates and separate active elapsed time. Notice or event loss shall not change
those metrics.

`ReceptionResumed` follows a `ReceptionStalled` whose blocked hand-off then went
through, and carries the stall's full length (§101). It is advisory in the same way,
so an observer may see a stall with no end reported.

---

# Part XXVI — Recommended Public Traits

## 138. Transport Contracts (push-based)

Per ADR-001 (§97.1), transports are push-based and split by output shape. These
are internal runtime contracts, not stable public traits — a public transport
trait would become a plugin seam, and plugin architecture is deferred
(Appendix A). The required shape is what matters, not the exact spelling: data
sources emit `ReceivedData`.

```rust
// Data-bearing sources: Serial, UDP.
// Serial runs its body on a dedicated OS thread; UDP on a Tokio task.
pub trait DataTransportRunner {
    fn run(
        self,
        out: tokio::sync::mpsc::Sender<ReceivedData>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> TransportJoinHandle;
}
```

There is no pull-based `receive()`. Lifecycle is cancel-then-await: the runtime
cancels the token, then awaits completion via `TransportJoinHandle`.

`TransportJoinHandle` unifies a Tokio task handle and a dedicated OS thread:

- Tokio tasks return their `tokio::task::JoinHandle`.
- Dedicated serial threads signal completion through an async-observable
  mechanism (e.g. a `oneshot`); joining a blocking thread shall not block a
  runtime worker.

```rust
pub struct ReceivedData {
    pub channel_id: ChannelId,
    // One read: a stream chunk (serial), or exactly one UDP datagram,
    // whose boundary is preserved as a recording detail (§15).
    pub payload: Vec<u8>,
    pub received_at: ChunkTime,
}

// Post-read monotonic capture per chunk. Wall clock is post-read by default and is
// replaced by Linux UDP kernel software metadata when present (§26). Per-byte arrival
// time is not represented.
pub struct ChunkTime {
    pub monotonic: std::time::Instant,
    pub wall_clock: std::time::SystemTime,
    pub wall_clock_source: ArrivalTimestampSource,
}

pub enum ArrivalTimestampSource { PostRead, KernelSoftware }
```

## 139. Message Extractor Trait

_Removed. There is no extractor (§20)._

## 140. Decoder Trait

_Removed. There is no decoder (§29)._

## 141. Renderer Trait

```rust
pub trait Renderer {
    // Render a span of stream bytes under the chosen Display Mode + character
    // rendering (§42–46) to display/recording text. There are no Messages.
    fn render(&self, bytes: &[u8]) -> RenderedOutput;
}
```

## 142. Recorder Traits

Two writers match the two recording systems (§51): a byte-exact raw writer and a rendered display writer.

```rust
#[async_trait::async_trait]
pub trait RawRecorder {
    /// Append one received chunk exactly as received.
    async fn write_chunk(&mut self, chunk: &ReceivedData) -> Result<(), RecordError>;
    async fn flush(&mut self) -> Result<(), RecordError>;
    /// Flush and close.
    async fn finalize(&mut self) -> Result<(), RecordError>;
}

#[async_trait::async_trait]
pub trait DisplayRecorder {
    async fn write_rendered(&mut self, output: &RenderedOutput) -> Result<(), RecordError>;
    async fn flush(&mut self) -> Result<(), RecordError>;
    async fn finalize(&mut self) -> Result<(), RecordError>;
    /// Write the gap line (§54) at the start of the segment that resumes after a
    /// gap that lost bytes. Does nothing unless the recording marks gaps.
    async fn mark_gap(&mut self, gap: &GapMark) -> Result<(), RecordError>;
}
```

Both implementations run as their own task draining a bounded queue (file I/O via
`spawn_blocking` or `tokio::fs`, buffered — ADR-001, §97.1). A full queue opens a
gap and recording continues in a new segment (§56.1); the producer never blocks.

## 143. Retention Store Trait

```rust
pub trait RetentionStore<T> {
    fn push(&mut self, item: T);
    fn clear(&mut self);
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool;
}
```

---

# Part XXVII — VS Code / Codex Development Setup

## 144. Recommended Tooling

Use:

- Rust stable toolchain
- VS Code
- rust-analyzer
- CodeLLDB
- Markdown All in One
- Codex extension
- Git

## 145. Rust Components

Install:

```bash
rustup component add clippy
rustup component add rustfmt
```

## 146. VS Code Settings

Recommended `.vscode/settings.json`:

```json
{
    "rust-analyzer.check.command": "clippy",
    "editor.formatOnSave": true,
    "[rust]": {
        "editor.defaultFormatter": "rust-lang.rust-analyzer"
    }
}
```

## 147. Development Order

Recommended implementation order (for the strip to stream-only, follow ADR-010's build order):

1. `listener-core` (`ChunkTime`, channel IDs/states)
2. transport contracts + `ReceivedData` + queue/backpressure tests (the single
   backpressure edge, §99)
3. `listener-runtime` stream pipeline skeleton (fan-out, failure isolation)
4. byte-bounded retention / stream scrollback
5. UDP transport
6. serial transport
7. raw recording (`.raw`), then rendering + display recording (`.disp`)
8. stream find/triggers (`BytePattern` across chunks, `Idle`)
9. config/schema + profiles (v1 refusal)
10. CLI, then GUI

Do not start with GUI.

---

# Part XXVIII — Testing and Verification

## 148. Testing Principle

Observable behavior matters more than implementation details.

Given identical input and configuration, Listener shall produce deterministic:

- Stream byte ordering
- Chunk / datagram ordering
- Find/trigger match results (byte offsets)
- Raw recording output

## 149. Unit Test Placement

Unit tests should live in `#[cfg(test)]` modules at the bottom of the file under test.

Integration tests shall live in the crate `tests/` directory.

## 150. Required Test Areas

Required tests:

- Byte-pattern find across receive-chunk boundaries (§50.2)
- Idle-rule firing and re-arming
- UDP datagram boundary preservation
- Stream-scrollback eviction (byte-bounded, ordered)
- Raw recording byte-exactness
- Display recording reflects the rendered view
- File rotation (hourly/daily, clean boundary, filesystem-safe name)
- Display Pause behavior
- State transitions
- Queue overflow handling (single backpressure edge; consumers drop/fault)
- Failure isolation
- Graceful shutdown

## 151. NMEA Tests

_Removed. There is no NMEA decoder to test (§29); NMEA data is exercised as ordinary stream bytes by the stream display/recording tests._

## 152. Backpressure Tests

Backpressure tests shall verify:

- A full Serial handoff preserves the pending block and stream order while bounded
  retries observe cancellation.
- Authoritative Serial stall state opens on the first `Full`, counts sub-threshold
  episodes, reports active elapsed time separately from completed aggregates, and
  completes exactly once on send success, cancellation, or receiver close.
- Stall-state synchronization recovers measured values after lock poisoning and
  never holds the state lock across retry sleep or transport I/O.
- A threshold-reaching retry makes at most one best-effort warning attempt, including
  when that retry succeeds; saturated notice or event queues may omit advisory output
  without changing stall metrics.
- Normal retry-loop exits finalize active state exactly once, and subsequent pipeline
  snapshots expose the completed totals with no active episode.
- Display/scrollback queue overflow does not stop reception.
- Recording failure faults recording but not reception.
- Stream-scrollback eviction is byte-bounded and preserves order.
- Diagnostics overflow drops low-priority entries first.

---

# Part XXIX — Acceptance Criteria

## 153. Channel Operation

A user shall be able to:

- Create Serial and UDP Channels from templates.
- Configure the parameters of the transport selected when each Channel was created.
- Start and Stop Channels independently.
- Run multiple Channels simultaneously.
- View Channel status.

## 154. TCP Connections

Removed with TCP receive (ADR-047); deferred, Appendix A.

## 155. Stream Find and Triggers

A user shall be able to:

- Define a `BytePattern` find rule and observe its matches fire: the rule's firings
  appear in the recent-matches log (snapshot `matches`, §165) and a `Mark` action
  splices its marker/timestamp inline at the matched offset (§50.2). (On-screen
  byte-range highlighting was removed — ADR-015.)
- Define an `Idle` rule and have it fire after the configured quiet time.
- Attach `Record` / `Notify` / `Mark` actions to a rule and observe them fire.

## 156. Display

A user shall be able to:

- View Raw, Rendered, and Hex display modes.
- Switch a Channel's one view among those modes (§48).
- Configure font, colour scheme, and character rendering.
- Pause and Resume display without affecting reception or recording.

Raw Display shall show actual data only and shall not insert structure of its own.

## 157. Liveness and Timing

`Listener` shall provide, per Channel:

- Total bytes received (§25)
- Rolling throughput and last-data time (§166)
- Cumulative and recent handoff and ingest-processing summaries
- Chunk size/inter-read-gap shape and ingest/Raw-recorder queue peaks
- Applicable completed Serial stall episode count/total/maximum plus separate active
  elapsed time, UDP drop-counter, and arrival-source facts
- One retained completed-run summary with an on-click clipboard report

Recording timestamps (§57), when enabled, use the per-chunk arrival time (§26).

## 158. Recording

A user shall be able to:

- Enable and disable recording per Channel.
- Select Raw Recording.
- Select Display Recording.
- Optionally include timestamps.

Recording shall:

- Begin only when enabled.
- Write no historical data.
- Continue during Display Pause.
- Not include metadata other than optional timestamps.
- Continue after a fault in a new segment, with the gap recorded (§56.1).
- Never write into a recording folder that has lost its marker (§59).

## 159. Profiles

A user shall be able to:

- Save a complete Listener workspace Profile.
- Load a Profile.
- Restore configured Channels and settings.

The GUI's Load and Save As dialogs open beside the open profile, or, when none
is open, in the profile folder: `listener/profiles` in the OS config folder
(`%APPDATA%` on Windows), made on first use (ADR-082). They accept a profile in
any folder. The CLI's `--profile` takes a file path.

Profile loading shall not:

- Start Channels.
- Begin recording.
- Restore runtime state.

A user shall be able to register one profile to resume on GUI launch, and cancel
the resume during its countdown (§70).

## 160. NMEA0183

_Removed. There is no NMEA decoder (§29); NMEA arrives as ordinary stream bytes._

---

# Part XXIX.1 — Acceptance Criteria — troubleshooting and long-run logging

The troubleshooting and long-run logging feature set is **required**,
not optional spec detail, and carries its own acceptance bar. Each criterion below
is unverified end-to-end until proven.

## 161. Serial Control Lines

A user shall be able to: see CTS/DSR/DCD/RI state live and observe it change; set
RTS/DTR at open and toggle them live while Running. Control-line activity shall not
affect reception or Recording (§14.2–§14.3). Under RTS/CTS flow control RTS is not
set from the GUI and reads "RTS high, set by flow control" on Windows, "RTS set
by flow control" elsewhere (ADR-073).

## 162. Auto-Reconnect

With auto-reconnect enabled on a Serial or UDP Channel, a transport fault shall
trigger automatic re-Start with backoff (`Faulted → Starting`, §9.1) until the
Channel starts. It is on by default; with it off, a Faulted Channel stays Faulted.
The GUI shall show the choice
and the attempt in words (§9.1).

## 163. File Rotation

An Hourly/Daily recording shall produce period files named
`<channel>_<start-time><ext>` with the correct extension (`.raw`/`.disp`),
finalize each file cleanly at the boundary (no gap, no backfill), and reject a
filesystem-unsafe channel name at config time (§59, §71). Every recording shall
start a numbered segment before exceeding its size cap, and a clock stepped back
shall not reopen an earlier file (§59).

## 164. Subsampling

_Removed (§50.1). Raw recording is byte-exact-or-off; there is no message-framed `.ssdat`._

## 165. Find and Triggers

Each match condition (`BytePattern` scanned across the stream, `Idle`) shall fire
its actions; `Record` shall begin at its match's first byte and stop after its
match's last byte, with no pre-match backfill; `Mark` shall annotate the display / `.disp` / events but never the raw
`.raw` stream (§50.2).

## 166. Liveness

A running Channel shall surface throughput (bytes/sec), total bytes received,
time-since-last-data, and a derived idle indicator, bounded and without affecting
reception (§91.1).

## 167. Network Live Adjustment

_Deferred (§76.1, Appendix A)._ Network parameters change through the
apply-pending restart (§13).

## 168. Recording Size and Free Space

Status shall surface each running recording's current file, bytes written, the
total size of its files, the free space on its drive, and the rotation
countdown (§56.2). Listener has no disk-space guard (ADR-076).

## 169. Unattended Operation

A headless CLI run shall start the Channels that can start, retry the others,
warn loudly while any is down, stop gracefully on the OS stop signals, and exit
with the §3.1 codes. Every diagnostic shall reach the persistent event log
(§118).

---

# Appendix A — Deferred Features

Deferred (ADR-023/ADR-024/ADR-047/ADR-076):

- Multiple simultaneous Display Views per Channel (§48 — one view with switchable
  modes ships; per-view render state would be required for independent pause)
- The TCP Listener and TCP Connection Channels (§16, ADR-047). The code was
  removed and returns with the feature, together with ADR-024's surfacing —
  per-connection snapshots/stream view, per-connection
  recording (needs §59 filename templating), per-connection match rules, and
  `recv_buffer_bytes` on accepted sockets — and a default connection cap,
  per-OS keepalive timings, and per-connection accept-error handling
- Export (§60–§64)
- A disk-space guard: a low-disk threshold per recording that warns, or pauses
  recording while reception continues (§56.2, ADR-076). Its code was removed;
  re-adding it needs a new decision
- Network live adjustment: receive buffer and multicast membership without a
  re-bind (§76.1, §167)

Deferred from Linemon (§50.3, ADR-070):

- A record button
- Time stamps at the start of each line
- Finding the baud rate automatically
- TCP
- Find

Deferred from Version 1:

- Automatic protocol detection
- Protocol field extraction
- CSV export
- JSON export
- Structured semantic export
- Session replay
- Plugin architecture
- TCP client mode
- Distributed operation
- Advanced synchronization recovery
- Pre-trigger / pre-match recording capture (§50.2)
- Automatic pruning of old recordings (retention is the operator's, §56.2)
- Power-loss durability for recordings (fsync)
- A source allow-list for untrusted networks
- Hard real-time guarantees

---

# Appendix B — Example Pipelines

## B.1 Serial NMEA

```text
Serial Port
  ↓
Byte Stream (verbatim; NMEA is just bytes)
  ↓
Fan-out
  ├─ Display (Rendered shows each CRLF as a line; Hex/Raw show the bytes)
  ├─ Raw Recording (.raw)
  ├─ Display Recording (.disp)
  └─ Find / Triggers (e.g. BytePattern "$GPGGA")
```

## B.2 UDP

```text
UDP Datagram (boundary preserved)
  ↓
Byte Stream
  ↓
Fan-out (Display / Raw Recording / Display Recording / Find)
```

## B.3 TCP

_Deferred with the TCP Listener (Appendix A); no code exists for it._

```text
TCP Listener Channel
  ↓
Accept Client
  ↓
TCP Connection Channel
  ↓
Byte Stream
  ↓
Fan-out (Display / Raw Recording / Display Recording / Find)
```

---

# Appendix C — Agent Guidance

General working directives for any coding agent or human contributor are in the
workspace-level [`AGENTS.md`](../../AGENTS.md) (tool-neutral; replaces the former
Codex-specific guidance) — implement from the spec, don't invent architecture, test
before adding transports, record decisions in the ADR.

The product-scope constraints that were previously restated here are **normative in
this specification**, not agent advice, and remain in their authoritative locations:

- *Deferred features* (no automatic protocol detection, no protocol field extraction,
  no CSV/JSON export, no TCP client mode) — Appendix A.
- *Immutable received chunks, GUI out of core* — §103 and listener [`ADR.md`](ADR.md)
  ADR-010 (decoders and Messages are removed).
- *Display formatting must not affect Raw Recording* — §5.6 / §53–§54.

