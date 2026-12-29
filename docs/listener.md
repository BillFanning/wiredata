# Listener

**Watch and record many ports at once, for as long as you need.** Each port is a
*channel* with its own display, recording and triggers.

```mermaid
flowchart LR
    S["Serial ports"] --> C["<b>Listener</b><br/>one channel per port"]
    U["UDP ports"] --> C
    C --> V["Display<br/>Raw, Rendered or Hex"]
    C --> G["Triggers"]
    G -.->|start or stop| R
    G -.->|mark or pause| V
    C --> R[("Recordings<br/>.raw and .disp")]
```

## What it does

- **Many channels.** Serial and UDP side by side, each started and stopped on its own
  or all at once.
- **Exact recording.** A `.raw` file holds the received bytes and nothing else. An
  optional index file beside it says when they arrived.
- **Display recording.** A `.disp` file saves what the display shows, as text you
  can read straight away. A `.raw` file is always only the received bytes; a `.disp`
  file can also hold:
  - precise timestamps, to the millisecond, beside the data your triggers pick out
  - marker lines
  - a note wherever data was missed, with its start and end times
- **New file each hour or day**, named for the channel and time, such as
  `GPS_2026-06-03_h08.raw`. Or use one file.
- **Recovers by itself** when:
  - a serial adapter is unplugged and comes back
  - a port is missing or busy at the start
  - the recording drive is removed and comes back, or fills up and is cleared
  - a file is deleted while it is being recorded
  - the computer restarts: tick **Resume this profile on launch**, and Listener
    starts recording again when it reopens
- **Says what it missed.** Interruptions and gaps it detects go in the event log
  and the end-of-run summary.

## Triggers

| When this happens | Listener can |
|---|---|
| A byte pattern arrives | Start or stop a recording |
| Any byte from a list you choose arrives | Put the arrival time or a marker line in the display |
| The line goes quiet for as long as you specify | Add a warning, or pause the display |

Any trigger can do any of these, except that a quiet period has no data to put
an arrival time beside.

## Two ways to run it

- **`listener-gui`:** set up channels, watch them, record them, and save a profile.
- **`listener`:** run that profile unattended. It retries failed ports, prints a
  summary when it stops, and sets an exit code scripts can check.

```sh
listener --profile site.toml     # run a saved setup
listener --udp 18180             # quick look at a UDP port
listener --serial COM3 --baud 9600
```

## Good to know

- Listener never deletes recordings. It shows the free space; clearing old files
  is up to you.
- If the recording drive is pulled while Listener runs, Listener keeps receiving and
  keeps trying the drive. When the same drive returns at the same path, recording
  carries on in the same folder and the gap is logged.
- Flow control lets Listener ask a fast sender to wait instead of losing data. Use
  XON/XOFF for text. For binary data on Linux use RTS/CTS, because XON/XOFF
  reserves two byte values for its signals.
- To run it as a service, see the [deployment guide](../deploy/README.md).

[All five programs](../README.md) · [Linemon](linemon.md) · [Talker](talker.md)
