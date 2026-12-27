# Linemon

**See what is coming out of one port, right now.** Pick a serial or UDP port,
press Start and watch the bytes arrive.

```mermaid
flowchart LR
    S["One serial port<br/>or one UDP port"] --> P["<b>Linemon</b>"]
    P --> R["Raw"]
    P --> T["Rendered"]
    P --> H["Hex"]
    R --> C["Copy to clipboard"]
    T --> C
    H --> C
```

## Use it to answer

- Is anything arriving at all?
- Is the baud rate right, or is this garbage?
- What are the exact bytes, including the ones that don't print?
- Is the other end raising its control lines?

## What it does

- **Three views of the same bytes.** Raw, Rendered and Hex. Switch at any time.
- **Changes take effect at once.** No need to close and reopen the port when
  changing the baud rate, parity or port while it runs. What was on screen stays,
  and a marker line shows where the setting changed.
- **Any baud rate.** Pick a common one or type your own.
- **Serial control lines.** CTS, DSR, DCD and RI are shown live. RTS and DTR are
  buttons you can set.
- **All three kinds of UDP.** Unicast, broadcast and multicast.
- **Pause, Clear and Copy.** Copy takes the whole scroll buffer, or just the text
  you select.
- **Remembers your settings** and, if you like, reopens the last port when it starts.

## Quick start

1. Open `linemon`.
2. Choose serial or UDP, then the port.
3. For serial, set the baud rate. Most devices use 8 data bits, no parity and
   1 stop bit.
4. Press **Start**. If you see garbage, try another baud rate while it runs.

## Good to know

- Linemon does not record. Use [Listener](listener.md) for that.
- While the display is paused, arriving bytes are lost.
- If the port fails, for example because the adapter was unplugged, Linemon says
  why and waits for you to press Start again.
- Linemon can watch a broadcast or multicast UDP port while Listener records it.
  Tick **Request shared port** in both.

[All five programs](../README.md) · [Listener](listener.md) · [Talker](talker.md)
