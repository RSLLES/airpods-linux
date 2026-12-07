//! The daemon: follows the AirPods' BlueZ connection, runs the AAP session, serves the CLI.

use std::future::pending;
use std::io;
use std::time::Duration;

use anyhow::{Context, bail};
use bluer::l2cap::{SeqPacket, SocketAddr};
use bluer::{Address, AddressType};
use futures_util::StreamExt;
use log::{debug, info, warn};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{sleep, timeout};
use zbus::fdo::ManagedObjects;
use zbus::{Connection, OwnedObjectPath, fdo, interface, proxy};

use crate::aap::{self, Battery, Charge, Component, Message, NoiseMode};
use crate::desktop;
use crate::policy::{self, Action};

const AAP_UUID: &str = "74ec2172-0bad-4d01-8f77-997b2be0722a";
pub const SERVICE: &str = "org.airpodslinux.Daemon";
const PATH: &str = "/org/airpodslinux/Daemon";

#[proxy(interface = "org.bluez.Device1", default_service = "org.bluez")]
trait Device1 {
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

#[proxy(
    interface = "org.airpodslinux.Daemon1",
    default_service = "org.airpodslinux.Daemon",
    default_path = "/org/airpodslinux/Daemon"
)]
pub trait Daemon1 {
    fn status(&self) -> fdo::Result<String>;
    fn set_noise_mode(&self, mode: &str) -> fdo::Result<()>;
}

enum Command {
    SetNoiseMode {
        mode: NoiseMode,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

struct Service {
    status: watch::Receiver<String>,
    commands: mpsc::Sender<Command>,
}

#[interface(name = "org.airpodslinux.Daemon1")]
impl Service {
    /// The text `airpods status` prints.
    fn status(&self) -> String {
        let mut status = self.status.borrow().clone();
        if !process_running("mpris-proxy") {
            status.push_str(
                "warning: mpris-proxy (from BlueZ) isn't running, \
                 so stem presses go to the iPhone while it's connected\n",
            );
        }
        status
    }

    /// Switches the noise control mode and waits for the AirPods to confirm it.
    async fn set_noise_mode(&self, mode: &str) -> fdo::Result<()> {
        let mode = NoiseMode::from_name(mode)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("unknown noise mode {mode:?}")))?;
        let (reply, confirmation) = oneshot::channel();
        self.commands
            .send(Command::SetNoiseMode { mode, reply })
            .await
            .map_err(|_| fdo::Error::Failed("the daemon is stopping".into()))?;
        match timeout(Duration::from_secs(1), confirmation).await {
            Ok(Ok(result)) => result.map_err(fdo::Error::Failed),
            Ok(Err(_)) => Err(fdo::Error::Failed("the AAP session closed".into())),
            Err(_) => Err(fdo::Error::Failed(format!(
                "the AirPods did not switch to {} within 1 s",
                mode.name()
            ))),
        }
    }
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

/// An open AAP session and what the AirPods reported in it.
struct Session {
    socket: SeqPacket,
    battery: Vec<Battery>,
    noise_mode: Option<NoiseMode>,
    /// Callers waiting for the AirPods to report the mode each asked for.
    noise_waiters: Vec<(NoiseMode, oneshot::Sender<Result<(), String>>)>,
    switching: policy::State,
    /// What the last `PausePlayers` paused.
    paused_players: Vec<desktop::PlayerProxy<'static>>,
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

    let (status_sender, status) = watch::channel(String::new());
    let (command_sender, mut commands) = mpsc::channel(8);
    let bus = zbus::connection::Builder::session()
        .name(SERVICE)
        // dbus-broker has no reply timeout: a hung media player would block us forever.
        .method_timeout(Duration::from_secs(2))
        .serve_at(
            PATH,
            Service {
                status,
                commands: command_sender,
            },
        )
        .build()
        .await
        .context("serving the D-Bus interface")?;

    let (category_sender, mut categories) = mpsc::channel(8);
    let desktop = desktop::watch(&bus, category_sender);
    tokio::pin!(desktop);
    let mut local = tokio::select! {
        Err(error) = &mut desktop => return Err(error),
        Some(category) = categories.recv() => category,
    };

    // Yields the current value first.
    let mut connected_changes = device.receive_connected_changed().await;
    let mut bluez_owner_changes = device.inner().receive_owner_changed().await?;
    let mut session: Option<Session> = None;
    // Why there's no session although BlueZ reports the AirPods connected.
    let mut session_error: Option<String> = None;
    let mut buffer = [0u8; 4096];
    loop {
        status_sender.send_replace(render(address, session.as_ref(), session_error.as_deref()));
        let result = tokio::select! {
            received = receive(session.as_ref(), &mut buffer) => match received {
                Ok(0) => Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                Ok(length) => {
                    let session = session.as_mut().expect("received from a session");
                    on_packet(session, local_address, &bus, &buffer[..length]).await
                }
                Err(error) => Err(error),
            },
            change = connected_changes.next() => {
                let connected = change.context("BlueZ property stream ended")?.get().await?;
                info!("AirPods {}", if connected { "connected" } else { "disconnected" });
                session = None;
                session_error = None;
                if connected {
                    match open(address).await {
                        Ok(socket) => session = Some(Session::new(socket, local_address, local)),
                        Err(error) => {
                            warn!("AAP session failed to open: {error}");
                            session_error = Some(error.to_string());
                        }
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
            Some(command) = commands.recv() => on_command(session.as_mut(), command).await,
            Some(category) = categories.recv() => {
                local = category;
                match session.as_mut() {
                    Some(session) => {
                        let actions = session.switching.on_local(local);
                        execute(session, local_address, &bus, actions).await
                    }
                    None => Ok(()),
                }
            }
            Err(error) = &mut desktop => return Err(error),
        };
        if let Err(error) = result {
            warn!("AAP session ended: {error}");
            session = None;
            session_error = Some(error.to_string());
        }
    }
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
    fn new(socket: SeqPacket, local_address: Address, local: aap::Category) -> Self {
        Self {
            socket,
            battery: Vec::new(),
            noise_mode: None,
            noise_waiters: Vec::new(),
            switching: policy::State::new(local_address, local),
            paused_players: Vec::new(),
        }
    }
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
    match message {
        Message::Battery(battery) => session.battery = battery,
        Message::NoiseMode(mode) => {
            session.noise_mode = Some(mode);
            let confirmed = session
                .noise_waiters
                .extract_if(.., |(wanted, _)| *wanted == mode);
            for (_, reply) in confirmed {
                // The caller may have timed out and gone.
                let _ = reply.send(Ok(()));
            }
        }
        _ => {}
    }
    execute(session, local_address, bus, actions).await
}

async fn on_command(session: Option<&mut Session>, command: Command) -> io::Result<()> {
    match command {
        Command::SetNoiseMode { mode, reply } => {
            // The caller timed out while we were busy: don't act behind its back.
            if reply.is_closed() {
                return Ok(());
            }
            let Some(session) = session else {
                let _ = reply.send(Err("the AirPods are not connected".into()));
                return Ok(());
            };
            if session.noise_mode == Some(mode) {
                let _ = reply.send(Ok(()));
                return Ok(());
            }
            session.socket.send(&aap::set_noise_mode(mode)).await?;
            session.noise_waiters.push((mode, reply));
            Ok(())
        }
    }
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

fn render(address: Address, session: Option<&Session>, session_error: Option<&str>) -> String {
    let Some(session) = session else {
        return match session_error {
            Some(error) => {
                format!("AirPods {address}: connected, but the AAP session failed: {error}\n")
            }
            None => format!("AirPods {address}: not connected\n"),
        };
    };
    let switching = &session.switching;
    let unknown = || "?".to_string();
    let battery = match session.battery.as_slice() {
        [] => unknown(),
        battery => battery
            .iter()
            .map(render_battery)
            .collect::<Vec<_>>()
            .join(", "),
    };
    let noise_mode = session
        .noise_mode
        .map_or_else(unknown, |mode| mode.name().into());
    let buds_in_ear = switching
        .buds_in_ear
        .map_or_else(unknown, |count| count.to_string());
    let hosts = match switching.hosts.as_deref() {
        None => unknown(),
        Some([]) => "none".to_string(),
        Some(hosts) => hosts
            .iter()
            .map(Address::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    };
    let owner = if switching.owner { "yes" } else { "no" };
    let source = switching
        .source
        .map_or_else(unknown, |(host, kind)| format!("{host} ({kind:?})"));
    format!(
        "AirPods {address}: connected\n\
         battery: {battery}\n\
         noise mode: {noise_mode}\n\
         buds in ear: {buds_in_ear}\n\
         other hosts: {hosts}\n\
         owner: {owner}\n\
         audio source: {source}\n"
    )
}

fn render_battery(battery: &Battery) -> String {
    let component = match battery.component {
        Component::Single => "AirPods",
        Component::Left => "left",
        Component::Right => "right",
        Component::Case => "case",
    };
    match battery.charge {
        Charge::Charging => format!("{component} {}% (charging)", battery.level),
        Charge::Discharging => format!("{component} {}%", battery.level),
        Charge::Disconnected => format!("{component} disconnected"),
    }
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
    fn status_tells_a_failed_session_from_a_disconnection() {
        let airpods = Address::new([0xF4, 0x33, 0xB7, 0x02, 0x77, 0x38]);
        assert_eq!(
            render(airpods, None, None),
            "AirPods F4:33:B7:02:77:38: not connected\n"
        );
        assert_eq!(
            render(airpods, None, Some("Connection refused")),
            "AirPods F4:33:B7:02:77:38: connected, but the AAP session failed: Connection refused\n"
        );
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
