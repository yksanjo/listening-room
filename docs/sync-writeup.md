# How listening-room keeps listeners in sync

*Draft for This Week in Rust. Submit as a PR adding a link to the next issue's
draft.*

listening-room is a small Rust app for peer-to-peer listening parties: one
person hosts a folder of music, friends join with a ticket, and everyone hears
the same track at the same moment. There's no server and no account — audio
goes straight from the host to each listener over QUIC, using
[iroh](https://github.com/n0-computer/iroh) and
[iroh-live](https://github.com/n0-computer/iroh-live) (Media over QUIC).

This post is about the two things that were harder than they looked: keeping
everyone at the same point in the song, and not going silent after the first
track.

## One continuous stream, not one stream per track

The obvious design is to publish a new broadcast source for each track. In the
iroh-live version I'm pinned to, that made listeners go silent after the first
song: swapping the source left them subscribed to a stream that had stopped.

So the host decodes every track, resamples it to 48 kHz stereo, and feeds the
tracks **back to back into one continuous audio stream**, encoded as Opus at
128 kbit/s. Listeners never see a track change, so there's no gap between
songs and nothing to re-subscribe to.

The cost is that the host does the decode-and-resample work for the whole
playlist up front, one track at a time, and the playlist loops forever.

## Pacing the publisher

The publisher can't just push frames as fast as it decodes them — iroh-live
drops audio that runs seconds ahead of real time. So `Output::write` stamps
each frame with a timestamp derived from how many samples it has sent, and
sleeps until that frame is due:

```rust
let at = Timestamp::from_micros(self.sent * 1_000_000 / u64::from(RATE))
    .expect("within the timestamp range");
self.sender.push(audio::Frame::new(at, data.into()))?;
self.sent += FRAME as u64;

// Real time: the publisher drops audio that runs seconds ahead.
let due = self.started + Duration::from_micros(self.sent * 1_000_000 / u64::from(RATE));
if let Some(wait) = due.checked_duration_since(Instant::now()) {
    thread::sleep(wait);
}
```

The timestamps are what listeners sync against. Because every listener
receives the same frames with the same timestamps, they all play the same
sample at the same wall-clock moment — the host's clock is the reference, and
each listener's buffer absorbs the network jitter.

## The listener buffer

Each listener subscribes to the stream with a 100–150 ms buffer. That's the
trade-off: a bigger buffer survives more jitter, a smaller one starts sooner.
With 100–150 ms, everyone is within a fraction of a second of everyone else —
close enough that a room full of people hears the same beat.

`room probe <ticket>` is a diagnostic for this. It prints how much audio
arrives every half second, which should read about 500 ms. If it doesn't, the
listener is starving or the network is dropping frames.

## Scaling

The audio is encoded **once**, and every listener gets copies of the same Opus
packets. No per-listener transcoding happens, so more listeners cost bandwidth,
not CPU.

| Setup | Limit | Example |
|---|---|---|
| Host serves everyone directly | Host's upload ÷ 128 kbit/s | 20 Mbit/s upload ≈ 150 listeners at most |
| Host pushes once to an `iroh-live-relay` | The relay's bandwidth | 1 Gbit/s server ≈ 7,000 listeners |

A relay only forwards packets, so a thousand small rooms fit on one 1 Gbit/s
link. Bandwidth is the budget, not compute.

## Status

Early prototype on a pre-release library (iroh-live pins moq's unreleased
`main`), so expect API changes upstream. Browser listeners go through
iroh-live's media relay and work in desktop Chrome once unmuted — the stock
viewer page starts muted with no unmute control, and a small patch adding a
Mute/Unmute button is waiting to be proposed upstream.

Code: https://github.com/yksanjo/listening-room
