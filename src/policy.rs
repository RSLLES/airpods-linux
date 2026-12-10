//! Apple's switching rules: when to take, release or relay, from what the AirPods report.

use std::collections::HashMap;

use bluer::Address;
use log::info;

use crate::aap::{CALL, Category, IDLE, Message, NOW_PLAYING, SourceType};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Take,
    Release,
    Relay { to: Address, category: Category },
    Announce { to: Address },
    PausePlayers,
    ResumePlayers,
}

/// Switching state of one AAP session.
#[derive(Debug)]
pub struct State {
    local_address: Address,
    /// Changes only on ownership reports, never when we send.
    owner: bool,
    /// Other hosts connected to the AirPods; None until reported.
    hosts: Option<Vec<Address>>,
    source: Option<(Address, SourceType)>,
    buds_in_ear: Option<u8>,
    remote_category: HashMap<Address, Category>,
    local: Category,
    /// Take once the reports allow it: we were playing when the AirPods connected.
    reconnect_take: bool,
    /// We paused because a bud left an ear: resume when a bud is back.
    ear_paused: bool,
}

impl State {
    /// The state at the start of a session, while the desktop is at `local`.
    pub fn new(local_address: Address, local: Category) -> Self {
        Self {
            local_address,
            owner: false,
            hosts: None,
            source: None,
            buds_in_ear: None,
            remote_category: HashMap::new(),
            local,
            reconnect_take: local >= NOW_PLAYING,
            ear_paused: false,
        }
    }

    /// Updates the state on a message from the AirPods and returns what to do.
    pub fn on_message(&mut self, message: &Message) -> Vec<Action> {
        let mut actions = Vec::new();
        match *message {
            Message::Ownership(owner) => {
                if self.owner && !owner {
                    info!("lost the AirPods");
                    actions.push(Action::PausePlayers);
                    self.ear_paused = false;
                }
                self.owner = owner;
            }
            Message::Hosts(ref hosts) => {
                let hosts: Vec<Address> = hosts
                    .iter()
                    .copied()
                    .filter(|&host| host != self.local_address)
                    .collect();
                let known = self.hosts.take().unwrap_or_default();
                for &host in hosts.iter().filter(|host| !known.contains(host)) {
                    actions.push(Action::Announce { to: host });
                    actions.push(Action::Relay {
                        to: host,
                        category: self.local,
                    });
                }
                self.remote_category.retain(|host, _| hosts.contains(host));
                self.hosts = Some(hosts);
                actions.extend(self.reconnect_edge());
            }
            Message::BudsInEar(count) => {
                let previous = self.buds_in_ear.replace(count);
                let removed = previous.is_some_and(|previous| count < previous);
                let returned = previous.is_some_and(|previous| count > previous);
                if removed
                    && self.local >= NOW_PLAYING
                    && self.source == Some((self.local_address, SourceType::Media))
                {
                    info!("a bud left an ear");
                    actions.push(Action::PausePlayers);
                    self.ear_paused = true;
                }
                if count == 0 {
                    self.ear_paused = false;
                }
                if returned && self.ear_paused {
                    info!("a bud is back in an ear");
                    actions.push(Action::ResumePlayers);
                    self.ear_paused = false;
                }
                actions.extend(self.reconnect_edge());
            }
            Message::AudioSource { host, kind } => {
                self.source = Some((host, kind));
                actions.extend(self.reconnect_edge());
            }
            Message::Category { host, category } => {
                self.remote_category.insert(host, category);
            }
            Message::OwnershipRequest { host } => {
                if self.local == CALL {
                    info!(
                        "refused to release the AirPods to {host}: local category {}",
                        self.local
                    );
                } else {
                    info!("releasing the AirPods to {host}");
                    actions.extend([Action::Release, Action::PausePlayers]);
                    self.ear_paused = false;
                }
            }
            Message::HandshakeReply => {}
        }
        actions
    }

    /// Updates the state on a change of the desktop's category and returns what to do.
    pub fn on_local(&mut self, local: Category) -> Vec<Action> {
        let previous = std::mem::replace(&mut self.local, local);
        if local == previous {
            return Vec::new();
        }
        let mut actions: Vec<Action> = self
            .hosts
            .iter()
            .flatten()
            .map(|&host| Action::Relay {
                to: host,
                category: local,
            })
            .collect();
        if local < NOW_PLAYING {
            self.reconnect_take = false;
        } else {
            self.ear_paused = false;
        }
        // A blocked take is not retried later: only a fresh rise to playing or a call takes.
        if local > previous && local >= NOW_PLAYING {
            if self.hosts.is_none() || self.source.is_none() || self.buds_in_ear.is_none() {
                // Too early in the session to decide: decide as on connection.
                self.reconnect_take = true;
            } else if self.may_take() {
                info!("taking the AirPods: local category {local}");
                actions.push(Action::Take);
            }
        }
        actions
    }

    fn reconnect_edge(&mut self) -> Option<Action> {
        let known = self.hosts.is_some() && self.source.is_some() && self.bud_in_ear();
        if !self.reconnect_take || !known {
            return None;
        }
        self.reconnect_take = false;
        self.may_take().then(|| {
            info!(
                "taking the AirPods on connection: local category {}",
                self.local
            );
            Action::Take
        })
    }

    fn may_take(&self) -> bool {
        let Some((host, kind)) = self.source else {
            return false;
        };
        let reported = match kind {
            SourceType::None => IDLE,
            SourceType::Media => NOW_PLAYING,
            SourceType::Call | SourceType::Other(_) => return false,
        };
        let remote = self.remote_category.get(&host).copied().unwrap_or(reported);
        let other_host = self.hosts.as_ref().is_some_and(|hosts| !hosts.is_empty());
        !self.owner && other_host && self.bud_in_ear() && self.local >= remote
    }

    /// Whether the last report had a bud in an ear.
    pub fn bud_in_ear(&self) -> bool {
        self.buds_in_ear.is_some_and(|count| count > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: Address = Address::new([0xE0, 0xD5, 0x5D, 0x98, 0x40, 0x67]);
    const PHONE: Address = Address::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

    fn hosts() -> Message {
        Message::Hosts(vec![PHONE, LOCAL])
    }

    fn source(kind: SourceType) -> Message {
        Message::AudioSource { host: PHONE, kind }
    }

    fn category(category: Category) -> Message {
        Message::Category {
            host: PHONE,
            category,
        }
    }

    /// An idle session with the phone connected and both buds in ear, after the init reports.
    fn session(kind: SourceType) -> State {
        let mut state = State::new(LOCAL, IDLE);
        for message in [hosts(), Message::BudsInEar(2), source(kind)] {
            state.on_message(&message);
        }
        state
    }

    #[test]
    fn relays_each_local_change_to_other_hosts() {
        let mut state = session(SourceType::None);
        state.on_message(&Message::Ownership(true));
        assert_eq!(
            state.on_local(201),
            [Action::Relay {
                to: PHONE,
                category: 201
            }]
        );
        assert_eq!(state.on_local(201), []);
    }

    #[test]
    fn new_host_gets_the_announcement_then_the_category() {
        let mut state = State::new(LOCAL, 201);
        assert_eq!(
            state.on_message(&hosts()),
            [
                Action::Announce { to: PHONE },
                Action::Relay {
                    to: PHONE,
                    category: 201
                }
            ]
        );
        assert_eq!(state.on_message(&hosts()), []);
    }

    #[test]
    fn takes_on_play_from_an_idle_phone() {
        let mut state = session(SourceType::None);
        assert_eq!(
            state.on_local(NOW_PLAYING),
            [
                Action::Relay {
                    to: PHONE,
                    category: NOW_PLAYING
                },
                Action::Take
            ]
        );
    }

    #[test]
    fn takes_on_play_from_a_playing_phone() {
        let mut state = session(SourceType::Media);
        state.on_message(&category(NOW_PLAYING));
        assert!(state.on_local(NOW_PLAYING).contains(&Action::Take));
    }

    #[test]
    fn no_take_during_a_remote_call() {
        let mut state = session(SourceType::Call);
        assert!(!state.on_local(NOW_PLAYING).contains(&Action::Take));
    }

    #[test]
    fn no_take_below_the_remote_category() {
        let mut state = session(SourceType::Media);
        state.on_message(&category(CALL));
        assert!(!state.on_local(NOW_PLAYING).contains(&Action::Take));
    }

    #[test]
    fn no_take_with_no_bud_in_ear() {
        let mut state = session(SourceType::None);
        state.on_message(&Message::BudsInEar(0));
        assert!(!state.on_local(NOW_PLAYING).contains(&Action::Take));
    }

    #[test]
    fn take_waits_for_the_first_audio_source_report() {
        let mut state = State::new(LOCAL, IDLE);
        state.on_message(&hosts());
        state.on_message(&Message::BudsInEar(2));
        assert!(!state.on_local(NOW_PLAYING).contains(&Action::Take));
        assert_eq!(state.on_message(&source(SourceType::None)), [Action::Take]);
    }

    #[test]
    fn no_take_when_already_owner() {
        let mut state = session(SourceType::None);
        state.on_message(&Message::Ownership(true));
        assert!(!state.on_local(NOW_PLAYING).contains(&Action::Take));
    }

    #[test]
    fn takes_on_a_local_call() {
        let mut state = session(SourceType::Media);
        state.on_message(&category(NOW_PLAYING));
        assert!(state.on_local(CALL).contains(&Action::Take));
    }

    #[test]
    fn stop_keeps_ownership_and_relays_idle() {
        let mut state = session(SourceType::None);
        state.on_local(NOW_PLAYING);
        state.on_message(&Message::Ownership(true));
        assert_eq!(
            state.on_local(IDLE),
            [Action::Relay {
                to: PHONE,
                category: IDLE
            }]
        );
    }

    #[test]
    fn blocked_take_is_not_retried() {
        let mut state = session(SourceType::Media);
        state.on_message(&category(NOW_PLAYING));
        state.on_message(&Message::BudsInEar(0));
        state.on_local(NOW_PLAYING);
        assert_eq!(state.on_message(&Message::BudsInEar(2)), []);
        state.on_message(&category(IDLE));
        assert_eq!(state.on_message(&source(SourceType::None)), []);
    }

    #[test]
    fn no_take_back_after_the_phone_pauses() {
        let mut state = session(SourceType::None);
        state.on_local(NOW_PLAYING);
        state.on_message(&Message::Ownership(true));
        state.on_message(&Message::OwnershipRequest { host: PHONE });
        state.on_message(&Message::Ownership(false));
        state.on_local(IDLE);
        state.on_message(&category(IDLE));
        assert_eq!(state.on_message(&source(SourceType::None)), []);
        assert!(state.on_local(NOW_PLAYING).contains(&Action::Take));
    }

    #[test]
    fn reconnect_takes_when_ear_report_comes_last() {
        let mut state = State::new(LOCAL, NOW_PLAYING);
        assert_eq!(state.on_message(&source(SourceType::Media)), []);
        state.on_message(&hosts());
        assert_eq!(state.on_message(&Message::BudsInEar(0)), []);
        assert_eq!(state.on_message(&Message::BudsInEar(1)), [Action::Take]);
        assert_eq!(state.on_message(&Message::BudsInEar(2)), []);
    }

    #[test]
    fn reconnect_take_dropped_when_no_other_host_is_reported() {
        let mut state = State::new(LOCAL, NOW_PLAYING);
        state.on_message(&Message::Hosts(vec![LOCAL]));
        state.on_message(&Message::BudsInEar(2));
        assert_eq!(
            state.on_message(&Message::AudioSource {
                host: LOCAL,
                kind: SourceType::Media
            }),
            []
        );
        state.on_message(&hosts());
        assert_eq!(state.on_message(&source(SourceType::Media)), []);
    }

    #[test]
    fn play_before_the_first_reports_takes_once_they_arrive() {
        let mut state = State::new(LOCAL, IDLE);
        assert_eq!(state.on_local(NOW_PLAYING), []);
        state.on_message(&hosts());
        state.on_message(&Message::BudsInEar(2));
        assert_eq!(state.on_message(&source(SourceType::None)), [Action::Take]);
    }

    #[test]
    fn no_reconnect_take_while_idle() {
        let mut state = State::new(LOCAL, IDLE);
        state.on_message(&hosts());
        state.on_message(&Message::BudsInEar(2));
        assert_eq!(state.on_message(&source(SourceType::None)), []);
    }

    #[test]
    fn reconnect_take_blocked_by_a_remote_call_is_dropped() {
        let mut state = State::new(LOCAL, NOW_PLAYING);
        state.on_message(&hosts());
        state.on_message(&Message::BudsInEar(2));
        assert_eq!(state.on_message(&source(SourceType::Call)), []);
        assert_eq!(state.on_message(&source(SourceType::None)), []);
    }

    #[test]
    fn reconnect_take_dropped_when_local_stops() {
        let mut state = State::new(LOCAL, NOW_PLAYING);
        state.on_message(&hosts());
        state.on_message(&source(SourceType::None));
        state.on_local(IDLE);
        state.on_local(201);
        assert_eq!(state.on_message(&Message::BudsInEar(2)), []);
    }

    #[test]
    fn releases_on_request_and_pauses() {
        let mut state = session(SourceType::None);
        state.on_local(NOW_PLAYING);
        assert_eq!(
            state.on_message(&Message::OwnershipRequest { host: PHONE }),
            [Action::Release, Action::PausePlayers]
        );
    }

    #[test]
    fn refuses_request_during_a_local_call() {
        let mut state = session(SourceType::None);
        state.on_local(CALL);
        assert_eq!(
            state.on_message(&Message::OwnershipRequest { host: PHONE }),
            []
        );
    }

    #[test]
    fn pauses_when_ownership_is_lost() {
        let mut state = session(SourceType::Media);
        state.on_message(&Message::Ownership(true));
        assert_eq!(
            state.on_message(&Message::Ownership(false)),
            [Action::PausePlayers]
        );
    }

    /// A session where the AirPods play the laptop's media.
    fn local_media_session() -> State {
        let mut state = session(SourceType::None);
        state.on_local(NOW_PLAYING);
        state.on_message(&Message::AudioSource {
            host: LOCAL,
            kind: SourceType::Media,
        });
        state
    }

    #[test]
    fn pauses_when_a_bud_leaves_an_ear_and_resumes_when_it_is_back() {
        let mut state = local_media_session();
        assert_eq!(
            state.on_message(&Message::BudsInEar(1)),
            [Action::PausePlayers]
        );
        assert_eq!(state.on_message(&Message::BudsInEar(1)), []);
        assert_eq!(
            state.on_message(&Message::BudsInEar(2)),
            [Action::ResumePlayers]
        );
    }

    #[test]
    fn no_resume_once_both_buds_are_out() {
        let mut state = local_media_session();
        state.on_message(&Message::BudsInEar(1));
        state.on_message(&Message::BudsInEar(0));
        assert_eq!(state.on_message(&Message::BudsInEar(1)), []);
        assert_eq!(state.on_message(&Message::BudsInEar(2)), []);
    }

    #[test]
    fn no_resume_after_the_phone_takes_the_airpods() {
        let mut state = local_media_session();
        state.on_message(&Message::BudsInEar(1));
        state.on_message(&Message::OwnershipRequest { host: PHONE });
        assert_eq!(state.on_message(&Message::BudsInEar(2)), []);
    }

    #[test]
    fn no_pause_when_a_bud_leaves_an_ear_during_phone_media() {
        let mut state = session(SourceType::Media);
        assert_eq!(state.on_message(&Message::BudsInEar(1)), []);
    }

    #[test]
    fn ignores_stale_ownership_loss() {
        let mut state = session(SourceType::Media);
        assert_eq!(state.on_message(&Message::Ownership(false)), []);
    }
}
