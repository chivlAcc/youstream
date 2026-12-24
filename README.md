# youstream

A headless camera streamer for YouTube Live (RTMPS) or your local network (HTTP, fragmented MP4),
with [fpgstream](../../../fpgstream) embedded in a single binary.

Targets: Linux x86-64, Linux ARM64, Windows x86-64.

## Run

Download your binary from Releases (on Linux, `chmod +x` it first).

```sh
youstream --self-test                     # check the embedded fpgstream
youstream --validate                      # check camera and settings
export YOUSTREAM_STREAM_KEY=xxxx-xxxx     # keeps the key out of your shell arguments
youstream --youtube
youstream --local-http                    # http://<this-machine>:8080
youstream --status
youstream --stop
```

On Windows PowerShell set the key with `$env:YOUSTREAM_STREAM_KEY="xxxx-xxxx"`.
`--local-http` listens on all interfaces by default, including its settings page: use it only on a network you trust.

## Disk and memory

- Linux runs fpgstream from memory and writes to disk only when you save a permanent profile.
- Windows cannot run a program from memory this way: fpgstream is written once to `%TEMP%` and reused.
- For a 4 GB machine, start at 1280x720, 30 fps, preset `ultrafast`, 2 threads (the last two are the defaults).

## Platform notes

- Linux needs `ca-certificates`; overlays need a TrueType font (for example `fonts-dejavu`).
- Manual exposure, gain and white balance work on Linux only and need `v4l-utils`.

## Build

Needs rustup, curl and bash. Windows binaries are built on Linux with `gcc-mingw-w64-x86-64`.

```sh
FPGSTREAM_REPO=<owner>/fpgstream bash scripts/build.sh linux-x86_64
```

## License

GPL-3.0. Releases embed fpgstream; its sources are attached to the fpgstream releases.
