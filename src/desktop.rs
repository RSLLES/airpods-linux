//! The desktop's audio category, from MPRIS players and PipeWire capture streams.

use std::convert::Infallible;
use std::process::Stdio;

use anyhow::{Context, bail};
use futures_util::{StreamExt, stream};
use log::{info, warn};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use zbus::message::Type;
use zbus::proxy::CacheProperties;
use zbus::{Connection, MatchRule, MessageStream, fdo, proxy};

use crate::aap::{CALL, Category, IDLE, NOW_PLAYING};
use crate::mic;

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";

#[proxy(
    interface = "org.mpris.MediaPlayer2.Player",
    default_path = "/org/mpris/MediaPlayer2"
)]
pub trait Player {
    fn pause(&self) -> zbus::Result<()>;
    fn play(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn playback_status(&self) -> zbus::Result<String>;
}

/// What the desktop does with audio.
#[derive(Debug)]
pub struct Activity {
    pub category: Category,
    pub airpods_mic_recorded: mic::Recorded,
}

/// Sends the desktop's activity, then again after every event; returns only on failure.
pub async fn watch(
    bus: &Connection,
    activities: mpsc::Sender<Activity>,
) -> anyhow::Result<Infallible> {
    let mut pactl = Command::new("pactl")
        .arg("subscribe")
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("running pactl subscribe")?;
    let mut pactl_events = BufReader::new(pactl.stdout.take().expect("piped")).lines();
    let player_changes = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface("org.freedesktop.DBus.Properties")
        .member("PropertiesChanged")
        .path("/org/mpris/MediaPlayer2")
        .arg(0, "org.mpris.MediaPlayer2.Player")
        .build()?;
    let players_coming_and_going = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg0ns("org.mpris.MediaPlayer2")
        .build()?;
    // zbus stops reading a connection while one of its signal queues is full, which would stall
    // method replies on it too: signals get their own connection.
    let signals = Connection::session().await?;
    let mut player_events = stream::select(
        MessageStream::for_match_rule(player_changes, &signals, None).await?,
        MessageStream::for_match_rule(players_coming_and_going, &signals, None).await?,
    );

    let (mut capture, mut airpods_mic_recorded) = read_capture().await?;
    let mut playing = !playing_players(bus).await?.is_empty();
    let mut logged = None;
    loop {
        let category = capture.max(if playing { NOW_PLAYING } else { IDLE });
        if logged != Some(category) {
            info!("local category {category}");
            logged = Some(category);
        }
        activities
            .send(Activity {
                category,
                airpods_mic_recorded,
            })
            .await?;
        tokio::select! {
            line = pactl_events.next_line() => {
                let Some(line) = line? else {
                    bail!("pactl subscribe exited");
                };
                if line.contains(" on source-output ") {
                    (capture, airpods_mic_recorded) = read_capture().await?;
                }
            }
            event = player_events.next() => {
                event.context("D-Bus connection closed")??;
                playing = !playing_players(bus).await?.is_empty();
            }
        }
    }
}

/// Pauses every MPRIS player that is playing, and returns them.
pub async fn pause_players(bus: &Connection) -> anyhow::Result<Vec<PlayerProxy<'static>>> {
    let players = playing_players(bus).await?;
    for player in &players {
        info!("pausing {}", player.inner().destination());
        if let Err(error) = player.pause().await {
            warn!("could not pause {}: {error}", player.inner().destination());
        }
    }
    Ok(players)
}

/// Resumes `players`.
pub async fn resume_players(players: Vec<PlayerProxy<'static>>) {
    for player in players {
        info!("resuming {}", player.inner().destination());
        if let Err(error) = player.play().await {
            warn!("could not resume {}: {error}", player.inner().destination());
        }
    }
}

async fn playing_players(bus: &Connection) -> anyhow::Result<Vec<PlayerProxy<'static>>> {
    let mut playing = Vec::new();
    for name in fdo::DBusProxy::new(bus).await?.list_names().await? {
        if !name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        let player = PlayerProxy::builder(bus)
            .destination(name.to_string())
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        // A player may quit between the listing and the query.
        match player.playback_status().await {
            Ok(status) if status == "Playing" => playing.push(player),
            Ok(_) => {}
            Err(error) => warn!("could not read the status of {name}: {error}"),
        }
    }
    Ok(playing)
}

/// From capture streams: a call or idle, and which AirPods mic sources they record.
async fn read_capture() -> anyhow::Result<(Category, mic::Recorded)> {
    Ok(classify_capture(
        &pactl_list("source-outputs").await?,
        &pactl_list("sources").await?,
    ))
}

async fn pactl_list(kind: &str) -> anyhow::Result<Vec<Value>> {
    let output = Command::new("pactl")
        .args(["-f", "json", "list", kind])
        .output()
        .await?;
    if !output.status.success() {
        bail!(
            "pactl list {kind} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Any mic capture counts as a call: browsers don't tag WebRTC capture with `media.role`.
fn classify_capture(source_outputs: &[Value], sources: &[Value]) -> (Category, mic::Recorded) {
    let source_name = |index: &Value| {
        sources
            .iter()
            .find(|source| source["index"] == *index)
            .and_then(|source| source["name"].as_str())
    };
    let records_a_mic = |output: &Value| {
        let properties = &output["properties"];
        let monitor = properties["stream.monitor"] == "true"
            || properties["stream.capture.sink"] == "true"
            || source_name(&output["source"]).is_some_and(|name| name.ends_with(".monitor"));
        !monitor
    };
    let recordings: Vec<&Value> = source_outputs
        .iter()
        .filter(|output| records_a_mic(output))
        .collect();
    let category = if recordings.is_empty() { IDLE } else { CALL };
    let recorded = |node_name| {
        recordings
            .iter()
            .any(|output| source_name(&output["source"]) == Some(node_name))
    };
    let airpods_mic_recorded = mic::Recorded {
        denoised: recorded(mic::DENOISED_NODE_NAME),
        raw: recorded(mic::RAW_NODE_NAME),
    };
    (category, airpods_mic_recorded)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn sources() -> Vec<Value> {
        vec![
            json!({"index": 53, "name": "alsa_output.pci-0000_05_00.6.HiFi__Speaker__sink.monitor"}),
            json!({"index": 54, "name": "alsa_input.pci-0000_05_00.6.HiFi__Mic1__source"}),
            json!({"index": 55, "name": "airpods_mic"}),
            json!({"index": 56, "name": "airpods_mic_raw"}),
        ]
    }

    fn capture(source: u32, properties: Value) -> Value {
        json!({"index": 4342, "source": source, "properties": properties})
    }

    #[test]
    fn untagged_mic_capture_is_a_call() {
        // Zen's capture during a Visio call.
        let outputs = [capture(
            54,
            json!({"application.name": "Zen", "media.name": "Visio - call"}),
        )];
        assert_eq!(
            classify_capture(&outputs, &sources()),
            (CALL, mic::Recorded::default())
        );
    }

    #[test]
    fn airpods_mic_capture_is_a_call_on_the_airpods_mic() {
        let denoised = [capture(55, json!({"application.name": "Discord"}))];
        let denoised_recorded = mic::Recorded {
            denoised: true,
            raw: false,
        };
        assert_eq!(
            classify_capture(&denoised, &sources()),
            (CALL, denoised_recorded)
        );
        let raw = [capture(56, json!({"application.name": "Discord"}))];
        let raw_recorded = mic::Recorded {
            denoised: false,
            raw: true,
        };
        assert_eq!(classify_capture(&raw, &sources()), (CALL, raw_recorded));
    }

    #[test]
    fn monitor_capture_is_not_a_call() {
        let outputs = [
            capture(53, json!({"media.role": "phone"})),
            capture(54, json!({"media.role": "phone", "stream.monitor": "true"})),
            capture(54, json!({"stream.capture.sink": "true"})),
            capture(55, json!({"stream.monitor": "true"})),
        ];
        assert_eq!(
            classify_capture(&outputs, &sources()),
            (IDLE, mic::Recorded::default())
        );
    }

    #[test]
    fn no_capture_is_idle() {
        assert_eq!(
            classify_capture(&[], &sources()),
            (IDLE, mic::Recorded::default())
        );
    }
}
