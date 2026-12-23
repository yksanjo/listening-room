# listening-room

Peer-to-peer listening rooms in Rust. One person hosts a folder of music, friends
join with a ticket, and everyone hears the same track at the same moment. There's
no server and no account: audio goes straight from the host to each listener over
QUIC, using [iroh](https://github.com/n0-computer/iroh) and
[iroh-live](https://github.com/n0-computer/iroh-live) (Media over QUIC).

## Install

On an Apple Silicon Mac, download `room-macos-arm64.tar.gz` from the
[latest release](https://github.com/yksanjo/listening-room/releases/latest), then:

```sh
tar xzf room-macos-arm64.tar.gz
xattr -d com.apple.quarantine room   # the binary isn't notarized
./room join <ticket>
```

Or build it. You need a recent stable Rust (built with 1.96).

```sh
cargo install --locked --git https://github.com/yksanjo/listening-room
# or, from a clone:
cargo build --release   # the binary is target/release/room
cargo test              # offline tests: resampling, channel mixdown, folder scan, shuffle
```

The first build takes several minutes. CI runs the tests and clippy on macOS.

## Host a room

```sh
room host ~/Music/my-folder           # shuffled
room host ~/Music/my-folder --in-order
```

It plays every mp3, wav, flac, m4a and ogg file in the folder and its subfolders,
loops the playlist, and prints a ticket:

```
Share this to let friends join:

  room join ilv1:v2pp3ft5...
```

The ticket stays the same across restarts because the room's key is saved in
`~/.listening-room.key`. Anyone with that key can host as your room, so keep it
private.

## Join a room

```sh
room join <ticket>
```

Joining works across networks: iroh punches through NATs and falls back to its
public relays when it can't connect directly.

## Browser listeners (experimental)

A browser can't connect to an iroh endpoint directly, so browser listeners go
through iroh-live's media relay. The host pushes the room to the relay once, and
the relay serves every browser:

```sh
# on a server with UDP and TCP port 4443 open
iroh-live-relay                      # prints its endpoint id

# on the host
room host ~/Music/my-folder --relay <relay endpoint id>
```

`room host` then prints the room's path on the relay. Browsers open
`http://<relay address>:4443/?name=<that path>`. App listeners can still join
with the ticket as usual.

**Status:** playback works in desktop Chrome, but the relay's built-in viewer page starts muted with no way to unmute it. Tested 2026-12-05 against a local relay at the pinned iroh-live rev:

- The browser connects and receives the room. Once unmuted by a click, it plays steadily (the 440 Hz test tone came through, with the FFT peak at 439.5 Hz and steady output over 40 s).
- The stock viewer creates its player `muted` at volume 0 and has no unmute control. A muted player doesn't fetch audio, so listeners hear nothing. A small patch to iroh-live's viewer adds a Mute/Unmute button, and it was tested the same way. It's waiting to be proposed upstream.
- With the relay bound to `127.0.0.1`, open the page at `http://127.0.0.1:4443/...`. `localhost` failed to connect in that setup.

The earlier failure in headless Chrome (playback falling behind) did not happen in a regular browser.

## How it works

- The host decodes each track and resamples it to 48 kHz stereo, then feeds the
  tracks back to back into **one continuous audio stream**, encoded as Opus at
  128 kbit/s. Listeners never see a track change, so there's no gap between
  songs. (In this iroh-live version, swapping the broadcast's source for each
  track made listeners go silent after the first song.)
- Each listener subscribes to that stream with a 100–150 ms buffer. Everyone is
  within a fraction of a second of everyone else.
- `room probe <ticket>` is a diagnostic. It prints how much audio arrives every
  half second, which should read about 500 ms.

## How far does it scale?

The audio is encoded **once**, and every listener gets copies of the same Opus
packets. No per-listener transcoding happens, so more listeners cost bandwidth,
not CPU.

| Setup | Limit | Example |
|---|---|---|
| Host serves everyone directly (this app today) | Host's upload ÷ 128 kbit/s | 20 Mbit/s upload ≈ 150 listeners at most |
| Host pushes once to an `iroh-live-relay` media relay | The relay's bandwidth | 1 Gbit/s server ≈ 7,000 listeners in total |
| Many rooms on one relay | Total bandwidth across all rooms | Forwarding doesn't decode, so rooms are cheap. Bandwidth is the cost |

So a thousand small rooms (say 7 listeners each) fit on one relay with a
1 Gbit/s link, because a relay only forwards packets. Bandwidth is the budget,
not compute. The host's own upload is what caps a single room today. The
next step for big rooms is attaching the host to a media relay
(`Node::attach_relay`). See iroh-live's
[relay guide](https://github.com/n0-computer/iroh-live/blob/main/docs/guides/publish-through-relay.md).

## Status

Early prototype on a pre-release library (iroh-live pins moq's unreleased
`main`). Expect API changes upstream.

## License

MIT OR Apache-2.0
