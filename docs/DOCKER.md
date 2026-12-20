# Bridge in Docker

The Docker image runs only the RTSP bridge: no app window, no setup assistant, no VLC. It serves every camera of an existing configuration until it is stopped. Create the configuration once with the desktop app ([setup](SETUP.md)), then move it to the machine that runs Docker.

## Build

```sh
docker build -t momcozy-bridge .
```

The image holds one Rust binary on a distroless base (about 15 MB). Without Docker, `cargo build --release -p momcozy-desktop --no-default-features` builds the same headless binary; it needs neither CMake nor the Linux GUI libraries.

## Configure

Copy `cameras.private.json` and the `bridge-N.private.json` files from the desktop data directory (`~/.momcozy-desktop`) into a private folder, e.g. `./data`.

Inside a container, `127.0.0.1` is the container itself. To reach the streams from the host or the LAN, set in each `bridge-N.private.json`:

```json
"audio-format": "copy",
"listen-host": "0.0.0.0",
"rtsp-user": "viewer",
"rtsp-password": "at-least-16-characters"
```

The bridge refuses a non-loopback `listen-host` without these credentials ([details](SECURITY.md)). Use a trusted LAN or VPN and never publish the ports to the Internet.

## Run

```sh
docker run -d --name momcozy-bridge --restart unless-stopped \
  --user "$(id -u):$(id -g)" -v "$PWD/data:/data" \
  -p 18554:18554 -p 18555:18555 momcozy-bridge
```

Or with Compose:

```yaml
services:
  momcozy-bridge:
    build: .
    restart: unless-stopped
    user: "1000:1000"   # owner of ./data
    volumes: ["./data:/data"]
    ports: ["18554:18554", "18555:18555"]   # the "port" of each camera
```

Watch with `rtsp://viewer:<password>@<docker-host>:18554/bm04_1` (use RTSP over TCP). `--user` must own the data folder, because the bridge keeps its files private (mode 0600/0700); without it the container runs as uid 65532.

If a camera bridge stops (for example when the session expires), the container exits and the restart policy starts it again. `docker logs` shows startup and errors; each camera's detailed log is `data/runtime/bm04_N/bridge.log`. A session renewed in the desktop app needs the new `bridge-N.private.json` files copied again.

Audio is the camera's original G.711: the image has no FFmpeg for `"audio-format": "aac"`.
