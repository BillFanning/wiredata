# Running listener unattended

These are examples, not an installer. `listener` does not install itself as a
service. Copy the file for your system, change the paths, and register it.

Talker's examples will follow when its CLI adopts the same contract.

## Before you start

- **Use a profile.** Save one from the GUI and run it once by hand with
  `listener --profile <file>` to check that every channel starts.
- **Turn reconnect on** for every channel that records. A channel that fails at
  start, or loses its device, is then retried while the others run. At start,
  listener warns about each recording channel that has reconnect off.
- **Use absolute paths** for recording destinations. The service does not run
  from your working folder.

## Linux: systemd

`linux/listener.service` runs listener as a `listener` user:

```sh
sudo useradd --system --create-home --home-dir /var/lib/listener \
    --groups dialout listener
sudo cp linux/listener.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now listener
```

- **Stop:** `sudo systemctl stop listener` sends SIGTERM. Listener finishes its
  files, prints "stopped" and a summary, and exits.
- **Output:** `journalctl -u listener`.
- **Event log:** `/var/lib/listener/.local/share/listener/logs`, one file per
  day. Old files are kept; remove them when they are no longer wanted.
- **Removable drive:** see below.

### Removable drive

With this setup, pulling the drive stops only the recordings on it. When it is
plugged back in, listener goes on in a new file by itself. Do not also list the
drive in `/etc/fstab`.

1. Find the drive's UUID and type: `lsblk -f`.
2. Edit `linux/media-recordings.mount`: put in the UUID (twice), the type, and
   the numbers that `id listener` prints.
3. Edit `/etc/systemd/system/listener.service`: remove the `#` in front of
   `ExecStartPre=`.
4. Unmount the drive if the desktop has mounted it, then run:

   ```sh
   sudo cp linux/media-recordings.mount /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable media-recordings.mount
   sudo systemctl start media-recordings.mount
   sudo systemctl restart listener
   ```

If the drive is missing at start, the service tries again every 10 seconds. None
of its channels run until the drive is mounted.

A drive pulled while recording can lose about the last minute, which Linux had
not yet written to it.

## Windows: Task Scheduler

`windows/listener-task.xml` is a scheduled task that starts listener by itself
every time the computer starts:

- It waits 30 seconds after Windows starts.
- Nobody needs to sign in.
- It runs under Windows' built-in SYSTEM account, not yours, so listener does not
  appear on your screen.

To add the task, open PowerShell with **Run as administrator** and run this from
the `deploy` folder:

```powershell
Register-ScheduledTask -TaskName "wiredata listener" -Xml (Get-Content -Raw .\windows\listener-task.xml)
```

- **Stop:** a restart or shutdown of Windows asks listener to stop, and it
  finishes its files first. Task Scheduler's **End** command terminates it
  without finishing its files. The files stay consistent up to the last flush
  (at most 1 s), and the next run repairs what it can of the timestamp index
  (listener spec §57).
- **Event log:** running as SYSTEM, it is in
  `C:\Windows\System32\config\systemprofile\AppData\Local\listener\logs`,
  one file per day. Old files are kept; remove them when they are no longer
  wanted.

## What a recording folder holds

Besides the recordings, a recording folder holds two kinds of file listener
manages. Leave them in place.

| File | What it is |
|---|---|
| `GPS_2026-10-01_part0002.raw` | A daily recording's second file, and so on. A file from an older version whose name is unclear, such as `…_12.raw`, is left as it is, and recording goes on in a new file. |
| `GPS_2026-10-01_h08.raw`, then `…_2.raw`, `…_3.raw` | A Raw recording. A new numbered segment starts at the size cap and after a gap. |
| `GPS_2026-10-01_h08.raw.idx` | Its timestamp index, when the timestamp sidecar is on. |
| `GPS_2026-10-01_h08.disp` | A Display recording. |
| `GPS.raw.lock`, `GPS.disp.lock`, `<segment>.lock`, `<segment>.idx.lock` | The lock that stops two recordings writing the same files, from this listener or another. Empty, and left behind when recording stops. That is expected: deleting a lock file while another program holds it would let two recorders in at once. Delete one only when no listener is running. |
| `<file>.wiredata-replace` | Pending overwrite or cleanup. Stop Listener and preserve this directory, the data and its index for recovery. Inspect both generations before clearing it. |
| `.wiredata-destination` | Identifies a recording folder by UUID. Keep it on its original disk. Start a recording normally on each older destination before using automatic Resume. |

## Exit codes

Listener returns one of these codes when it ends:

| Code | Meaning |
|---|---|
| 0 | Healthy, or every outage recovered |
| 1 | Internal error |
| 2 | Invalid profile, nothing could start, or `--require-all` failed |
| 3 | Degraded: a channel never started, or was down at the stop |
| 4 | A recording could not finish its files at the stop |

For codes 3 and 4, the summary printed just before the end says which channel and
why.
