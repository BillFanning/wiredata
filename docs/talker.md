# Talker

**Send test messages to one device, several, or every device on the network, on
schedule.** Build the messages, set how often each one goes out, and press Start.

```mermaid
flowchart LR
    subgraph T["Talker: four channels"]
        G["<b>GPS</b><br/>Position: 1000 ms<br/>HDT: 50 ms"]
        B["<b>Raw bytes</b><br/>every 5000 ms"]
        W["<b>Depth</b><br/>Depth: 500 ms<br/>Temp: 500 ms"]
        M["<b>Motion</b><br/>every 20 ms"]
    end
    G -->|"serial 38400,8,N,1"| D1["One device"]
    B -->|"serial 9600,8,N,1"| D2["One device"]
    W -->|"UDP multicast"| D3["Several devices"]
    M -->|"UDP broadcast"| N["Every device<br/>on the network"]
```

- A **channel** is one port. It can send many messages, each at its own rate.
- Run many channels at once, serial and UDP together.

## What it can send

- **Hex:** any bytes you like
- **Text:** UTF-8, UTF-16 or ASCII, with four code pages. You can insert bytes
  that don't print.
- **NMEA 0183:** 28 sentence types, including GGA, RMC, HDT, DPT and AIS, plus
  proprietary ones. Time fields can be kept current.

## Around each message

```mermaid
flowchart LR
    T["Timestamp<br/>optional"] --- P["Your message"] --- K["Checksum<br/>optional"]
```

- **Timestamp:** local or UTC, with or without the date and milliseconds
- **Checksum:** XOR, CRC-8, CRC-16 or CRC-32. It can be **wrong on purpose**, to
  see how your device copes.

## Where it can send

- **Serial**, at any baud rate, with RTS and DTR under your control. RS-422 works
  through an adapter, and so does RS-485 if the adapter switches direction itself.
- **UDP unicast**, to one device
- **UDP broadcast**, to every device on the network
- **UDP multicast**, to every device that has joined a group

## While it runs

- **Change it live.** Set a new rate for any message, or switch RTS and DTR,
  without stopping.
- **See what goes out**, as hex or text, before and after you press Start.
- **See how well it keeps time.** Talker shows what was sent, failed or missed, how
  far behind schedule it got, and where to look when something is wrong.
- **Keep in step with the clock.** Messages can go out exactly on the UTC second, or
  on any multiple of their interval.

## Two ways to run it

- **`talker-gui`:** build messages, watch them go out and save a profile.
- **`talker`:** run a saved profile from a script.

```sh
talker --profile-path test.toml          # run a saved setup
talker --profile-path test.toml --echo   # and print what is sent
```

## Good to know

- **Speed:** each message can go out about 100 times a second, and many can do it
  at once. In our tests on a Windows PC, one UDP channel sent 50 different messages
  at that rate, 5,000 a second in all, with about 99% or more going out.
- **Checks that it fits the line:** for a serial port, Talker works out how much of
  the line your messages will use, before you press Start.
- **If it falls behind,** Talker skips the missed sends and counts them. It never
  sends a burst to catch up.
- **If the port goes away,** Talker keeps trying and carries on when it returns.
- **"Sent" means handed to the port.** Talker can't tell whether the device got it.

[All five programs](../README.md) · [Linemon](linemon.md) · [Listener](listener.md)
