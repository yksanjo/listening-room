//! Listening rooms over iroh.
//!
//! `room host <folder>` plays a folder of music as one live audio stream and
//! prints a ticket. `room join <ticket>` plays that stream through the
//! speaker. Every listener hears the same track at the same moment.

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use iroh::{EndpointId, protocol::Router};
use iroh_live::{
    BroadcastTicket, EndpointConfig, Node, NodeConfig, RelayConfig, layout::LiveLayout,
    load_or_create_secret_key,
    media::{
        AudioEncoding, AudioMode, LocalBroadcast, PlayerConfig, SubscriptionExt,
        audio::playback::Engine,
    },
};

mod playlist;

const ROOM: &str = "room";
const USAGE: &str = "usage:
  room host <folder> [--in-order] [--relay <relay endpoint id>]
  room join <ticket>";
const AUDIO_EXTS: &[&str] = &["mp3", "wav", "flac", "m4a", "aac", "ogg"];

#[tokio::main]
async fn main() -> Result<()> {
    // Warnings by default, plus the player's "audio playing" line.
    // RUST_LOG=info shows everything.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "warn,symphonia=error,symphonia_bundle_mp3=error,moq_ext_player::player::audio=info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_target(false).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("host") => {
            let folder = args.get(1).context(USAGE)?;
            let shuffle = !args.iter().any(|a| a == "--in-order");
            let relay = match args.iter().position(|a| a == "--relay") {
                Some(i) => Some(
                    args.get(i + 1)
                        .context("--relay needs the media relay's endpoint id")?
                        .parse::<EndpointId>()
                        .context("that relay endpoint id is not valid")?,
                ),
                None => None,
            };
            host(Path::new(folder), shuffle, relay).await
        }
        Some("join") => join(args.get(1).context("usage: room join <ticket>")?).await,
        // Diagnostic: prints how much audio arrives in each half second.
        Some("probe") => probe(args.get(1).context("usage: room probe <ticket>")?).await,
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

async fn host(folder: &Path, shuffle: bool, relay: Option<EndpointId>) -> Result<()> {
    let mut tracks = find_tracks(folder)?;
    if tracks.is_empty() {
        bail!("no audio files ({}) in {}", AUDIO_EXTS.join(", "), folder.display());
    }
    if shuffle {
        shuffle_in_place(&mut tracks);
    } else {
        tracks.sort();
    }
    println!("{} tracks in {}", tracks.len(), folder.display());

    // A key kept on disk gives the room the same ticket after a restart.
    let key_path = dirs_home().join(".listening-room.key");
    let key = load_or_create_secret_key(&key_path).context("reading the room key")?;
    let endpoint = EndpointConfig::default().with_secret_key(key).bind().await?;
    let layout = LiveLayout::default();
    let node = Node::new(endpoint.clone(), layout.config());
    let router = node.mount(Router::builder(endpoint)).spawn();

    let broadcast: LocalBroadcast = layout.publish(&node, ROOM)?;
    let ticket = layout.ticket(node.id(), ROOM)?;
    println!("\nShare this to let friends join:\n\n  room join {ticket}\n");

    // Also push the room to a media relay, which serves it to browsers.
    let link = match relay {
        Some(relay) => {
            let link = node.attach_relay(RelayConfig::iroh(relay).with_consume(false))?;
            let path = format!("live/{}/{ROOM}", node.id());
            println!("Pushing to media relay {}. Browsers open:\n", relay.fmt_short());
            println!("  http://<relay address>:4443/?name={path}\n");
            Some(link)
        }
        None => None,
    };

    // One continuous source for the whole playlist, so listeners never lose the track.
    let count = tracks.len();
    let source = playlist::start(tracks, move |i, track| {
        let name = track.file_stem().unwrap_or_default().to_string_lossy();
        println!("now playing [{}/{count}] {name}", i + 1);
    });
    broadcast.set_audio(source, AudioEncoding::music())?;

    tokio::signal::ctrl_c().await?;
    println!("\nclosing the room");
    if let Some(link) = link {
        link.detach().await;
    }
    router.shutdown().await?;
    Ok(())
}

async fn join(ticket: &str) -> Result<()> {
    let ticket: BroadcastTicket = ticket.parse().context("that ticket is not valid")?;
    let endpoint = EndpointConfig::default().bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());

    println!("joining the room...");
    let subscription = node.subscribe_ticket(&ticket).await?;
    let engine = Engine::open(Default::default()).await?;
    let config = PlayerConfig::default().with_audio(AudioMode::Play(engine));
    let _player = subscription.remote_broadcast().play(config)?;
    println!("listening. Ctrl+C to leave");

    tokio::signal::ctrl_c().await?;
    node.shutdown().await;
    endpoint.close().await;
    Ok(())
}

async fn probe(ticket: &str) -> Result<()> {
    let ticket: BroadcastTicket = ticket.parse().context("that ticket is not valid")?;
    let endpoint = EndpointConfig::default().bind().await?;
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    let subscription = node.subscribe_ticket(&ticket).await?;
    let player = subscription
        .remote_broadcast()
        .play(PlayerConfig::default().with_audio(AudioMode::Decode))?;
    let mut frames = player.audio_frames();
    let start = tokio::time::Instant::now();
    let mut window = Duration::ZERO;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.tick().await;
    loop {
        tokio::select! {
            frame = frames.next() => match frame {
                Some(frame) => window += frame.duration(),
                None => break,
            },
            _ = tick.tick() => {
                println!("t={:5.1}s audio={:4}ms", start.elapsed().as_secs_f32(), window.as_millis());
                window = Duration::ZERO;
            }
        }
    }
    Ok(())
}

fn find_tracks(folder: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut dirs = vec![folder.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| AUDIO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
            {
                found.push(path);
            }
        }
    }
    Ok(found)
}

/// Fisher-Yates with a small xorshift seeded from the clock.
fn shuffle_in_place<T>(items: &mut [T]) {
    let mut seed = SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
    for i in (1..items.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        items.swap(i, (seed % (i as u64 + 1)) as usize);
    }
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_tracks_walks_subfolders_and_ignores_other_files() {
        let root = std::env::temp_dir().join(format!("listening-room-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("album/disc 2")).unwrap();
        for name in ["a.mp3", "album/b.FLAC", "album/disc 2/c.m4a", "cover.jpg", "notes.txt", "album/no-extension"] {
            std::fs::write(root.join(name), b"").unwrap();
        }
        let mut found: Vec<String> = find_tracks(&root)
            .unwrap()
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().into_owned())
            .collect();
        found.sort();
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, ["a.mp3", "album/b.FLAC", "album/disc 2/c.m4a"]);
    }

    #[test]
    fn find_tracks_reports_a_missing_folder() {
        assert!(find_tracks(Path::new("/definitely/not/a/folder")).is_err());
    }

    #[test]
    fn shuffle_keeps_every_track_exactly_once() {
        let mut items: Vec<u32> = (0..200).collect();
        shuffle_in_place(&mut items);
        let mut sorted = items.clone();
        sorted.sort();
        assert_eq!(sorted, (0..200).collect::<Vec<_>>());
        shuffle_in_place(&mut [0u32; 0]);
        shuffle_in_place(&mut [7u32]);
    }
}
