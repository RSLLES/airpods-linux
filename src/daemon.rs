//! The daemon: follows the AirPods' BlueZ connection and runs the AAP session.

use std::future::pending;
use std::io;
use std::time::Duration;

use anyhow::{Context, bail};
use bluer::l2cap::{SeqPacket, SocketAddr};
use bluer::{Address, AddressType};
use futures_util::StreamExt;
use log::{debug, info, warn};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use zbus::fdo::ManagedObjects;
use zbus::{Connection, OwnedObjectPath, fdo, proxy};

use crate::aap::{self, Message};
use crate::desktop;
use crate::mic::{self, Mic};
use crate::policy::{self, Action};

const AAP_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";

#[proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
trait Device1 {
    fn connect(&self) -> zbus::Result<()>;
    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn paired(&self) -> zbus::Result<bool>;
    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> zbus::Result<Vec<String>>;
    #[zbus(property)]
    fn address(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn adapter(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(interface = "org.bluez.Adapter1", default_service = "org.bluez")]
trait Adapter1 {
    #[zbus(property)]
    fn address(&self) -> zbus::Result<String>;
}

/// Whether a process named `name` runs, as `pgrep -x` tells.
fn process_running(name: &str) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        std::fs::read_to_string(process.path().join("comm"))
            .is_ok_and(|comm| comm.trim_end() == name)
    })
}

/// An open AAP session, what the AirPods reported in it, and their mic.
struct Session {
    socket: SeqPacket,
    switching: policy::State,
    /// What the last `PausePlayers` paused.
    paused_players: Vec<desktop::PlayerProxy<'static>>,
    mic: Mic,
}

/// Runs until BlueZ, PipeWire or a bus goes away.
pub async fn run() -> anyhow::Result<()> {
    let system = Connection::system().await?;
    let objects = fdo::ObjectManagerProxy::builder(&system)
        .destination("org.bluez")
        .path("/")
        .build()
        .await?
        .get_managed_objects()
        .await?;
    check_device_id(&objects)?;
    let device = find_airpods(&system, objects).await?;
    let address: Address = device.address().await?.parse()?;
    let adapter = Adapter1Proxy::builder(&system)
        .path(device.adapter().await?)
        .build()
        .await?;
    let local_address: Address = adapter.address().await?.parse()?;
    info!("AirPods {address}, local adapter {local_address}");

    let bus = zbus::connection::Builder::session()
        // dbus-broker has no reply timeout: a hung media player would block us forever.
        .method_timeout(Duration::from_secs(2))
        .build()
        .await?;

    let (activity_sender, mut activities) = mpsc::channel(8);
    let desktop = desktop::watch(&bus, activity_sender);
    tokio::pin!(desktop);
    let mut local = tokio::select! {
        Err(error) = &mut desktop => return Err(error),
        Some(activity) = activities.recv() => activity.category,
    };

    // Yields the current value first.
    let mut connected_changes = device.receive_connected_changed().await;
    let mut bluez_owner_changes = device.inner().receive_owner_changed().await?;
    let mut session: Option<Session> = None;
    let mut buffer = [0u8; 4096];
    loop {
        let result = tokio::select! {
            received = receive(session.as_ref(), &mut buffer) => match received {
                Ok(0) => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                Ok(length) => {
                    let session = session.as_mut().expect("received from a session");
                    let packet = &buffer[..length];
                    match aap::mic_frames(packet) {
                        Some(frames) => {
                            session.mic.feed(&frames).context("feeding the AirPods mic")?;
                            Ok(())
                        }
                        None => on_packet(session, local_address, &bus, packet).await,
                    }
                }
                Err(error) => Err(error),
            },
            change = connected_changes.next() => {
                let connected = change.context("BlueZ property stream ended")?.get().await?;
                info!("AirPods {}", if connected { "connected" } else { "disconnected" });
                session = None;
                if connected {
                    match open(address).await {
                        Ok(socket) => session = Some(Session::new(socket, local_address, local)?),
                        Err(error) => warn!("AAP session failed to open: {error}"),
                    }
                    if !process_running("mpris-proxy") {
                        warn!(
                            "mpris-proxy (from BlueZ) isn't running, \
                             so stem presses go to the iPhone while it's connected"
                        );
                    }
                }
                Ok(())
            }
            owner = bluez_owner_changes.next() => {
                if owner.flatten().is_none() {
                    bail!("org.bluez lost its bus owner");
                }
                Ok(())
            }
            Some(activity) = activities.recv() => {
                local = activity.category;
                match session.as_mut() {
                    Some(session) => {
                        let actions = session.switching.on_local(local);
                        match execute(session, local_address, &bus, actions).await {
                            Ok(()) => follow_recording(session, activity.airpods_mic_recorded).await,
                            error => error,
                        }
                    }
                    None => Ok(()),
                }
            }
            Err(error) = &mut desktop => return Err(error),
        };
        if let Err(error) = result {
            warn!("AAP session ended: {error}");
            let worn = session
                .take()
                .is_some_and(|session| session.switching.bud_in_ear());
            if worn && error.kind() == io::ErrorKind::ConnectionReset {
                reconnect(device.clone());
            }
        }
    }
}

/// Connects the AirPods again in 2 s: they drop us when the bud holding their links leaves the ear.
fn reconnect(device: Device1Proxy<'static>) {
    info!("the AirPods dropped us while worn: reconnecting in 2 s");
    tokio::spawn(async move {
        sleep(Duration::from_secs(2)).await;
        if let Err(error) = device.connect().await {
            warn!("reconnecting the AirPods failed: {error}");
        }
    });
}

/// Fails unless every adapter presents Apple's DeviceID, without which the AirPods refuse to switch.
fn check_device_id(objects: &ManagedObjects) -> anyhow::Result<()> {
    for (path, interfaces) in objects {
        let Some(adapter) = interfaces.get("org.bluez.Adapter1") else {
            continue;
        };
        let modalias = match adapter.get("Modalias") {
            Some(modalias) => <&str>::try_from(modalias)?,
            None => "",
        };
        if !modalias.starts_with("bluetooth:v004C") {
            bail!(
                "{} lacks Apple's DeviceID: add `DeviceID = bluetooth:004C:0000:0000` under [General] \
                 in /etc/bluetooth/main.conf, run `sudo systemctl restart bluetooth`, then re-pair the AirPods",
                path.as_str()
            );
        }
    }
    Ok(())
}

/// The first paired device, by object path, that speaks AAP.
async fn find_airpods(
    system: &Connection,
    objects: ManagedObjects,
) -> anyhow::Result<Device1Proxy<'static>> {
    let mut paths: Vec<_> = objects
        .into_iter()
        .filter(|(_, interfaces)| interfaces.contains_key("org.bluez.Device1"))
        .map(|(path, _)| path)
        .collect();
    paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    for path in paths {
        let device = Device1Proxy::builder(system).path(path).build().await?;
        if device.paired().await? && device.uuids().await?.iter().any(|uuid| uuid == AAP_UUID) {
            return Ok(device);
        }
    }
    bail!("no paired AirPods: no paired device offers the AAP service {AAP_UUID}")
}

/// Connects the AAP channel and asks the AirPods for their reports.
async fn open(address: Address) -> io::Result<SeqPacket> {
    let address = SocketAddr::new(address, AddressType::BrEdr, aap::PSM);
    // The kernel would wait 40 s, blocking the whole loop.
    let socket = timeout(Duration::from_secs(10), SeqPacket::connect(address))
        .await
        .map_err(|_| {
            io::Error::new(io::ErrorKind::TimedOut, "AAP connect timed out after 10 s")
        })??;
    socket.send(&aap::HANDSHAKE).await?;
    match timeout(Duration::from_secs(3), handshake_reply(&socket)).await {
        Ok(result) => result?,
        Err(_) => warn!("no handshake reply within 3 s, continuing"),
    }
    socket.send(&aap::FEATURES).await?;
    sleep(Duration::from_millis(300)).await;
    socket.send(&aap::NOTIFICATIONS).await?;
    info!("AAP session open");
    Ok(socket)
}

async fn handshake_reply(socket: &SeqPacket) -> io::Result<()> {
    let mut buffer = [0u8; 4096];
    loop {
        let length = socket.recv(&mut buffer).await?;
        let packet = &buffer[..length];
        if aap::parse(packet) == Some(Message::HandshakeReply) {
            debug!("handshake reply {}", hex(packet));
            return Ok(());
        }
        warn!("ignored before the handshake reply: {}", hex(packet));
    }
}

/// The next packet of the session; never resolves without a session.
async fn receive(session: Option<&Session>, buffer: &mut [u8]) -> io::Result<usize> {
    match session {
        Some(session) => session.socket.recv(buffer).await,
        None => pending().await,
    }
}

impl Session {
    fn new(
        socket: SeqPacket,
        local_address: Address,
        local: aap::Category,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            socket,
            switching: policy::State::new(local_address, local),
            paused_players: Vec::new(),
            mic: Mic::new()?,
        })
    }
}

/// Makes the AirPods stream their mic exactly while an app records from it.
async fn follow_recording(session: &mut Session, recorded: mic::Recorded) -> io::Result<()> {
    let was_streaming = session.mic.streaming();
    session.mic.follow(recorded);
    let command: &[u8] = match (was_streaming, session.mic.streaming()) {
        (false, true) => &aap::MIC_START,
        (true, false) => &aap::MIC_STOP,
        _ => return Ok(()),
    };
    session.socket.send(command).await?;
    Ok(())
}

async fn on_packet(
    session: &mut Session,
    local_address: Address,
    bus: &Connection,
    packet: &[u8],
) -> io::Result<()> {
    debug!("received {}", hex(packet));
    let Some(message) = aap::parse(packet) else {
        return Ok(());
    };
    info!("{message:?}");
    let actions = session.switching.on_message(&message);
    execute(session, local_address, bus, actions).await
}

async fn execute(
    session: &mut Session,
    local_address: Address,
    bus: &Connection,
    actions: Vec<Action>,
) -> io::Result<()> {
    for action in actions {
        info!("{action:?}");
        let packets = match action {
            Action::Take => vec![aap::set_ownership(true)],
            Action::Release => vec![aap::set_ownership(false)],
            Action::Relay { to, category } => {
                vec![aap::category_relay(local_address, to, category)]
            }
            Action::Announce { to } => aap::announcement(local_address, to).to_vec(),
            Action::PausePlayers => {
                session.paused_players =
                    desktop::pause_players(bus).await.unwrap_or_else(|error| {
                        warn!("could not pause players: {error}");
                        Vec::new()
                    });
                continue;
            }
            Action::ResumePlayers => {
                desktop::resume_players(std::mem::take(&mut session.paused_players)).await;
                continue;
            }
        };
        for packet in packets {
            debug!("sending {}", hex(&packet));
            session.socket.send(&packet).await?;
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use zbus::names::OwnedInterfaceName;
    use zbus::{OwnedVariant, Str};

    use super::*;

    fn adapter_with(modalias: &str) -> ManagedObjects {
        let modalias = OwnedVariant::from(Str::from(modalias.to_string()));
        let interface = OwnedInterfaceName::try_from("org.bluez.Adapter1").unwrap();
        let path = OwnedObjectPath::try_from("/org/bluez/hci0").unwrap();
        HashMap::from([(
            path,
            HashMap::from([(interface, HashMap::from([("Modalias".into(), modalias)]))]),
        )])
    }

    #[test]
    fn accepts_apple_device_id() {
        assert!(check_device_id(&adapter_with("bluetooth:v004Cp0000d0000")).is_ok());
    }

    #[test]
    fn finds_processes_by_name() {
        let this_test = std::fs::read_to_string("/proc/self/comm").unwrap();
        assert!(process_running(this_test.trim_end()));
        assert!(!process_running("no-such-process"));
    }

    #[test]
    fn rejects_default_device_id() {
        let error = check_device_id(&adapter_with("usb:v1D6Bp0246d0558")).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("DeviceID = bluetooth:004C:0000:0000")
        );
    }
}
