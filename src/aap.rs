//! Apple Accessory Protocol (AAP) over L2CAP: packet builders and parser for the subset we use.

use bluer::Address;

pub const PSM: u16 = 0x1001;

pub const HANDSHAKE: [u8; 16] = [
    0x00, 0x00, 0x04, 0x00, 0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
pub const FEATURES: [u8; 14] = [
    0x04, 0x00, 0x04, 0x00, 0x4D, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
pub const NOTIFICATIONS: [u8; 10] = [0x04, 0x00, 0x04, 0x00, 0x0F, 0x00, 0xFF, 0xFF, 0xFF, 0xFF];

const HEADER: [u8; 4] = [0x04, 0x00, 0x04, 0x00];
const HANDSHAKE_REPLY: [u8; 4] = [0x01, 0x00, 0x04, 0x00];

const BATTERY: u16 = 0x04;
const EARS: u16 = 0x06;
const CONTROL: u16 = 0x09;
const AUDIO_SOURCE: u16 = 0x0E;
const RELAY_OUT: u16 = 0x10;
const RELAY_IN: u16 = 0x11;
const HOSTS: u16 = 0x2E;

const CONTROL_OWNERSHIP: u8 = 0x06;
const CONTROL_NOISE_MODE: u8 = 0x0D;

/// Audio category a host relays: 100 idle, 200 mic without call, 201 audio, 301 Now Playing, 501 call.
pub type Category = u16;
pub const IDLE: Category = 100;
pub const NOW_PLAYING: Category = 301;
pub const CALL: Category = 501;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseMode {
    Off = 1,
    Anc = 2,
    Transparency = 3,
    Adaptive = 4,
}

impl NoiseMode {
    /// The mode named as on the command line.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "off" => Some(Self::Off),
            "anc" => Some(Self::Anc),
            "transparency" => Some(Self::Transparency),
            "adaptive" => Some(Self::Adaptive),
            _ => None,
        }
    }

    /// The command-line name of the mode.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Anc => "anc",
            Self::Transparency => "transparency",
            Self::Adaptive => "adaptive",
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Off),
            2 => Some(Self::Anc),
            3 => Some(Self::Transparency),
            4 => Some(Self::Adaptive),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Component {
    Single,
    Right,
    Left,
    Case,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charge {
    Charging,
    Discharging,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    pub component: Component,
    pub level: u8,
    pub charge: Charge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceType {
    None,
    Call,
    Media,
    Other(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    HandshakeReply,
    Battery(Vec<Battery>),
    BudsInEar(u8),
    NoiseMode(NoiseMode),
    Ownership(bool),
    AudioSource {
        host: Address,
        kind: SourceType,
    },
    /// Hosts connected to the AirPods, the local one included.
    Hosts(Vec<Address>),
    Category {
        host: Address,
        category: Category,
    },
    OwnershipRequest {
        host: Address,
    },
}

/// The message in a received packet, or None if it is not one we use.
pub fn parse(packet: &[u8]) -> Option<Message> {
    if packet.starts_with(&HANDSHAKE_REPLY) {
        return Some(Message::HandshakeReply);
    }
    if !packet.starts_with(&HEADER) {
        return None;
    }
    let opcode = u16::from_le_bytes([*packet.get(4)?, *packet.get(5)?]);
    match opcode {
        BATTERY => parse_battery(packet).map(Message::Battery),
        EARS => {
            let in_ear = packet
                .get(6..8)?
                .iter()
                .filter(|&&state| state == 0)
                .count();
            Some(Message::BudsInEar(in_ear as u8))
        }
        CONTROL => match (*packet.get(6)?, *packet.get(7)?) {
            (CONTROL_NOISE_MODE, value) => NoiseMode::from_byte(value).map(Message::NoiseMode),
            (CONTROL_OWNERSHIP, value) => Some(Message::Ownership(value == 1)),
            _ => None,
        },
        AUDIO_SOURCE => {
            let kind = match *packet.get(12)? {
                0 => SourceType::None,
                1 => SourceType::Call,
                2 => SourceType::Media,
                other => SourceType::Other(other),
            };
            Some(Message::AudioSource {
                host: reversed_address(packet.get(6..12)?),
                kind,
            })
        }
        HOSTS => {
            let count = usize::from(*packet.get(8)?);
            let entries = packet.get(9..9 + count * 8)?;
            let hosts = entries
                .chunks(8)
                .map(|entry| address(&entry[..6]))
                .collect();
            Some(Message::Hosts(hosts))
        }
        RELAY_IN => {
            let host = reversed_address(packet.get(6..12)?);
            if contains(packet, b"SetOwnershipToFalse") {
                return Some(Message::OwnershipRequest { host });
            }
            let category =
                opack::read_dict(packet.get(15..)?)
                    .into_iter()
                    .find_map(|(key, value)| match (key, value) {
                        ("otherDeviceAudioCategory", opack::Value::Int(n)) => {
                            Category::try_from(n).ok()
                        }
                        _ => None,
                    })?;
            Some(Message::Category { host, category })
        }
        _ => None,
    }
}

fn parse_battery(packet: &[u8]) -> Option<Vec<Battery>> {
    let count = usize::from(*packet.get(6)?);
    let entries = packet.get(7..7 + count * 5)?;
    let batteries = entries
        .chunks(5)
        .filter_map(|entry| {
            let component = match entry[0] {
                0x01 => Component::Single,
                0x02 => Component::Right,
                0x04 => Component::Left,
                0x08 => Component::Case,
                _ => return None,
            };
            let charge = match entry[3] {
                0x01 => Charge::Charging,
                0x02 => Charge::Discharging,
                0x04 => Charge::Disconnected,
                _ => return None,
            };
            Some(Battery {
                component,
                level: entry[2],
                charge,
            })
        })
        .collect();
    Some(batteries)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn address(bytes: &[u8]) -> Address {
    Address::new(bytes.try_into().expect("6 bytes"))
}

fn reversed_address(bytes: &[u8]) -> Address {
    let mut address = address(bytes);
    address.reverse();
    address
}

fn control(id: u8, value: u8) -> Vec<u8> {
    let mut packet = HEADER.to_vec();
    packet.extend_from_slice(&[CONTROL as u8, 0x00, id, value, 0x00, 0x00, 0x00]);
    packet
}

/// Asks the AirPods to switch to `mode`.
pub fn set_noise_mode(mode: NoiseMode) -> Vec<u8> {
    control(CONTROL_NOISE_MODE, mode as u8)
}

/// Takes (`true`) or releases (`false`) the AirPods.
pub fn set_ownership(owns: bool) -> Vec<u8> {
    control(CONTROL_OWNERSHIP, u8::from(owns))
}

fn relay(target: Address, dict: &[u8]) -> Vec<u8> {
    let mut target = target;
    target.reverse();
    let length = u16::try_from(1 + dict.len()).expect("relay dict fits a u16 length");
    let mut packet = HEADER.to_vec();
    packet.extend_from_slice(&RELAY_OUT.to_le_bytes());
    packet.extend_from_slice(&target.0);
    packet.extend_from_slice(&length.to_le_bytes());
    packet.push(0x01);
    packet.extend_from_slice(dict);
    packet
}

fn media_info(
    app: &str,
    streaming: &str,
    local: Address,
    name: &str,
    category: Category,
) -> Vec<u8> {
    let mut dict = opack::dict(5);
    opack::write_str(&mut dict, "playingApp");
    opack::write_str(&mut dict, app);
    opack::write_str(&mut dict, "hostStreamingState");
    opack::write_str(&mut dict, streaming);
    opack::write_str(&mut dict, "btAddress");
    opack::write_str(&mut dict, &local.to_string());
    opack::write_str(&mut dict, "btName");
    opack::write_str(&mut dict, name);
    opack::write_str(&mut dict, "otherDeviceAudioCategory");
    opack::write_int(&mut dict, i64::from(category));
    dict
}

fn new_tipi(local: Address, name: &str, nearby_audio_score: i64) -> Vec<u8> {
    let mut dict = opack::dict(5);
    opack::write_str(&mut dict, "idleTime");
    opack::write_int(&mut dict, 0);
    opack::write_str(&mut dict, "newTipi");
    dict.push(opack::TRUE);
    opack::write_str(&mut dict, "btAddress");
    opack::write_str(&mut dict, &local.to_string());
    opack::write_str(&mut dict, "btName");
    opack::write_str(&mut dict, name);
    opack::write_str(&mut dict, "nearbyAudioScore");
    opack::write_int(&mut dict, nearby_audio_score);
    dict
}

/// Relays our audio category to `target`, as a Mac does.
pub fn category_relay(local: Address, target: Address, category: Category) -> Vec<u8> {
    let dict = if category == CALL {
        media_info("NA", "YES", local, "Mac", CALL)
    } else {
        media_info("Unknown", "NO", local, "Mac", category)
    };
    relay(target, &dict)
}

/// Introduces us to `target`, a host that just appeared, as a Mac does.
pub fn announcement(local: Address, target: Address) -> [Vec<u8>; 2] {
    [
        relay(target, &media_info("NA", "NO", local, "Mac", IDLE)),
        relay(target, &new_tipi(local, "Mac", 6)),
    ]
}

/// The subset of Apple's OPACK serialization that relays use.
mod opack {
    pub const TRUE: u8 = 0x01;
    const FALSE: u8 = 0x02;
    const DICT_UNTIL_END: u8 = 0xEF;
    const END: u8 = 0x03;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Value<'a> {
        Str(&'a str),
        Int(i64),
        /// A bool, a back-reference or a non-UTF-8 string.
        Unknown,
    }

    pub fn dict(entries: u8) -> Vec<u8> {
        assert!(entries < 15);
        vec![0xE0 + entries]
    }

    pub fn write_str(out: &mut Vec<u8>, s: &str) {
        assert!(s.len() <= 32, "long strings are not needed");
        out.push(0x40 + s.len() as u8);
        out.extend_from_slice(s.as_bytes());
    }

    pub fn write_int(out: &mut Vec<u8>, n: i64) {
        if (0..=39).contains(&n) {
            out.push(0x08 + n as u8);
        } else if let Ok(n) = i8::try_from(n) {
            out.push(0x30);
            out.extend_from_slice(&n.to_le_bytes());
        } else if let Ok(n) = i16::try_from(n) {
            out.push(0x31);
            out.extend_from_slice(&n.to_le_bytes());
        } else if let Ok(n) = i32::try_from(n) {
            out.push(0x32);
            out.extend_from_slice(&n.to_le_bytes());
        } else {
            out.push(0x33);
            out.extend_from_slice(&n.to_le_bytes());
        }
    }

    /// The entries of the dict at the start of `buf`, up to the first one that can't be read.
    pub fn read_dict(buf: &[u8]) -> Vec<(&str, Value<'_>)> {
        let mut entries = Vec::new();
        let count = match buf.first() {
            Some(&DICT_UNTIL_END) => usize::MAX,
            Some(&tag @ 0xE0..=0xEE) => usize::from(tag - 0xE0),
            _ => return entries,
        };
        let mut pos = 1;
        while entries.len() < count && buf.get(pos) != Some(&END) {
            let Some((Value::Str(key), after_key)) = read(buf, pos) else {
                break;
            };
            let Some((value, after_value)) = read(buf, after_key) else {
                break;
            };
            entries.push((key, value));
            pos = after_value;
        }
        entries
    }

    /// The value at `pos` and the position after it, or None for a truncated value or an unknown tag.
    fn read(buf: &[u8], pos: usize) -> Option<(Value<'_>, usize)> {
        let tag = *buf.get(pos)?;
        let start = pos + 1;
        let string = |len: usize, start: usize| {
            let bytes = buf.get(start..start + len)?;
            let value = std::str::from_utf8(bytes).map_or(Value::Unknown, Value::Str);
            Some((value, start + len))
        };
        match tag {
            TRUE | FALSE => Some((Value::Unknown, start)),
            0x08..=0x2F => Some((Value::Int(i64::from(tag - 0x08)), start)),
            0x30..=0x33 => {
                let width = 1 << (tag - 0x30);
                let bytes = buf.get(start..start + width)?;
                let mut n = [if bytes[width - 1] & 0x80 != 0 {
                    0xFF
                } else {
                    0
                }; 8];
                n[..width].copy_from_slice(bytes);
                Some((Value::Int(i64::from_le_bytes(n)), start + width))
            }
            0x40..=0x60 => string(usize::from(tag - 0x40), start),
            0x61 => string(usize::from(*buf.get(start)?), start + 1),
            0x62 => {
                let len = u16::from_le_bytes([*buf.get(start)?, *buf.get(start + 1)?]);
                string(usize::from(len), start + 2)
            }
            0xA0..=0xBF => Some((Value::Unknown, start)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: Address = Address::new([0xE0, 0xD5, 0x5D, 0x98, 0x40, 0x67]);
    const PHONE: Address = Address::new([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);

    fn hex(dump: &str) -> Vec<u8> {
        dump.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    /// A relay received from PHONE carrying `dict`.
    fn relay_in(dict: &[u8]) -> Vec<u8> {
        let mut packet = relay(PHONE, dict);
        packet[4] = RELAY_IN as u8;
        packet
    }

    // iPhone relays captured on macOS (mhijazi1/librepods aacp.rs, APPLE_MEDIA_INFORMATION_* and
    // APPLE_TIPI_*), with the iPhone's address zeroed.
    const APPLE_IDLE_100: &str = "e5 4a 70 6c 61 79 69 6e 67 41 70 70 47 55 6e 6b 6e 6f 77 6e 52 68 6f 73 74 53 74 72 65 61 6d 69 6e 67 53 74 61 74 65 42 4e 4f 49 62 74 41 64 64 72 65 73 73 51 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 46 62 74 4e 61 6d 65 46 69 50 68 6f 6e 65 58 6f 74 68 65 72 44 65 76 69 63 65 41 75 64 69 6f 43 61 74 65 67 6f 72 79 30 64";
    const APPLE_SPOTIFY_301: &str = "e5 4a 70 6c 61 79 69 6e 67 41 70 70 52 63 6f 6d 2e 73 70 6f 74 69 66 79 2e 63 6c 69 65 6e 74 52 68 6f 73 74 53 74 72 65 61 6d 69 6e 67 53 74 61 74 65 43 59 45 53 49 62 74 41 64 64 72 65 73 73 51 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 46 62 74 4e 61 6d 65 46 69 50 68 6f 6e 65 58 6f 74 68 65 72 44 65 76 69 63 65 41 75 64 69 6f 43 61 74 65 67 6f 72 79 31 2d 01";
    const APPLE_CALL_501: &str = "e5 4a 70 6c 61 79 69 6e 67 41 70 70 61 26 63 6f 6d 2e 61 70 70 6c 65 2e 69 70 54 65 6c 65 70 68 6f 6e 79 2e 43 61 6c 6c 41 75 64 69 6f 53 65 72 76 69 63 65 52 68 6f 73 74 53 74 72 65 61 6d 69 6e 67 53 74 61 74 65 43 59 45 53 49 62 74 41 64 64 72 65 73 73 51 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 46 62 74 4e 61 6d 65 46 69 50 68 6f 6e 65 58 6f 74 68 65 72 44 65 76 69 63 65 41 75 64 69 6f 43 61 74 65 67 6f 72 79 31 f5 01";
    const APPLE_NEW_TIPI_SCORE_6: &str = "e5 48 69 64 6c 65 54 69 6d 65 08 47 6e 65 77 54 69 70 69 01 49 62 74 41 64 64 72 65 73 73 51 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 3a 30 30 46 62 74 4e 61 6d 65 46 69 50 68 6f 6e 65 50 6e 65 61 72 62 79 41 75 64 69 6f 53 63 6f 72 65 0e";
    // The iPhone's Hijackv2 request (same source, APPLE_HIJACK_REQUEST).
    const APPLE_HIJACK: &str = "e5 4a 6c 6f 63 61 6c 73 63 6f 72 65 30 64 46 72 65 61 73 6f 6e 48 48 69 6a 61 63 6b 76 32 51 61 75 64 69 6f 52 6f 75 74 69 6e 67 53 63 6f 72 65 31 2d 01 5f 61 75 64 69 6f 52 6f 75 74 69 6e 67 53 65 74 4f 77 6e 65 72 73 68 69 70 54 6f 46 61 6c 73 65 01 4b 72 65 6d 6f 74 65 73 63 6f 72 65 a5";

    #[test]
    fn parses_battery() {
        let packet = hex("04 00 04 00 04 00 03 02 01 64 02 01 04 01 63 01 01 08 01 11 02 01");
        let battery = |component, level, charge| Battery {
            component,
            level,
            charge,
        };
        assert_eq!(
            parse(&packet),
            Some(Message::Battery(vec![
                battery(Component::Right, 100, Charge::Discharging),
                battery(Component::Left, 99, Charge::Charging),
                battery(Component::Case, 17, Charge::Discharging),
            ]))
        );
    }

    #[test]
    fn battery_skips_unknown_status() {
        let packet = hex("04 00 04 00 04 00 02 02 01 64 00 01 04 01 63 02 01");
        assert_eq!(
            parse(&packet),
            Some(Message::Battery(vec![Battery {
                component: Component::Left,
                level: 99,
                charge: Charge::Discharging
            }]))
        );
    }

    #[test]
    fn truncated_battery_is_ignored() {
        assert_eq!(parse(&hex("04 00 04 00 04 00 02 02 01 64 02 01")), None);
    }

    #[test]
    fn counts_buds_in_ear() {
        assert_eq!(
            parse(&hex("04 00 04 00 06 00 00 00")),
            Some(Message::BudsInEar(2))
        );
        assert_eq!(
            parse(&hex("04 00 04 00 06 00 00 01")),
            Some(Message::BudsInEar(1))
        );
        assert_eq!(
            parse(&hex("04 00 04 00 06 00 02 02")),
            Some(Message::BudsInEar(0))
        );
    }

    #[test]
    fn parses_control() {
        assert_eq!(
            parse(&hex("04 00 04 00 09 00 0D 03 00 00 00")),
            Some(Message::NoiseMode(NoiseMode::Transparency))
        );
        assert_eq!(
            parse(&hex("04 00 04 00 09 00 06 01 00 00 00")),
            Some(Message::Ownership(true))
        );
        assert_eq!(
            parse(&hex("04 00 04 00 09 00 06 00 00 00 00")),
            Some(Message::Ownership(false))
        );
        assert_eq!(parse(&hex("04 00 04 00 09 00 34 01 00 00 00")), None);
    }

    #[test]
    fn builds_control() {
        assert_eq!(
            set_noise_mode(NoiseMode::Anc),
            hex("04 00 04 00 09 00 0D 02 00 00 00")
        );
        assert_eq!(set_ownership(true), hex("04 00 04 00 09 00 06 01 00 00 00"));
        assert_eq!(
            set_ownership(false),
            hex("04 00 04 00 09 00 06 00 00 00 00")
        );
    }

    #[test]
    fn parses_audio_source() {
        assert_eq!(
            parse(&hex("04 00 04 00 0E 00 FF EE DD CC BB AA 02")),
            Some(Message::AudioSource {
                host: PHONE,
                kind: SourceType::Media
            })
        );
        assert_eq!(
            parse(&hex("04 00 04 00 0E 00 FF EE DD CC BB AA 01")),
            Some(Message::AudioSource {
                host: PHONE,
                kind: SourceType::Call
            })
        );
    }

    #[test]
    fn parses_hosts() {
        let packet =
            hex("04 00 04 00 2E 00 00 00 02 AA BB CC DD EE FF 01 02 E0 D5 5D 98 40 67 03 04");
        assert_eq!(parse(&packet), Some(Message::Hosts(vec![PHONE, LOCAL])));
        assert_eq!(
            parse(&hex("04 00 04 00 2E 00 00 00 00")),
            Some(Message::Hosts(vec![]))
        );
    }

    #[test]
    fn parses_handshake_reply() {
        assert_eq!(
            parse(&hex("01 00 04 00 00 00")),
            Some(Message::HandshakeReply)
        );
    }

    #[test]
    fn encodes_opack_ints() {
        let encoded = |n| {
            let mut out = Vec::new();
            opack::write_int(&mut out, n);
            out
        };
        assert_eq!(encoded(100), [0x30, 0x64]);
        assert_eq!(encoded(201), [0x31, 0xC9, 0x00]);
        assert_eq!(encoded(301), [0x31, 0x2D, 0x01]);
        assert_eq!(encoded(501), [0x31, 0xF5, 0x01]);
        assert_eq!(encoded(6), [0x0E]);
    }

    #[test]
    fn decodes_signed_opack_ints() {
        assert_eq!(
            opack::read_dict(&hex("e1 41 61 30 c9")),
            [("a", opack::Value::Int(-55))]
        );
    }

    #[test]
    fn reads_apple_categories() {
        for (dump, category) in [
            (APPLE_IDLE_100, 100),
            (APPLE_SPOTIFY_301, 301),
            (APPLE_CALL_501, 501),
        ] {
            assert_eq!(
                parse(&relay_in(&hex(dump))),
                Some(Message::Category {
                    host: PHONE,
                    category
                })
            );
        }
    }

    #[test]
    fn reads_dict_until_end_marker() {
        let dict = hex("ef 41 61 0a 41 62 a3 03 41 63 0b");
        assert_eq!(
            opack::read_dict(&dict),
            [("a", opack::Value::Int(2)), ("b", opack::Value::Unknown)]
        );
    }

    #[test]
    fn stops_reading_at_unknown_tag() {
        let dict = hex("e2 41 61 0a 41 62 d0 41 63 0b");
        assert_eq!(opack::read_dict(&dict), [("a", opack::Value::Int(2))]);
    }

    #[test]
    fn detects_ownership_request_by_text() {
        assert_eq!(
            parse(&relay_in(&hex(APPLE_HIJACK))),
            Some(Message::OwnershipRequest { host: PHONE })
        );
    }

    #[test]
    fn dicts_match_apple_captures() {
        let zero = Address::any();
        assert_eq!(
            media_info("Unknown", "NO", zero, "iPhone", 100),
            hex(APPLE_IDLE_100)
        );
        assert_eq!(new_tipi(zero, "iPhone", 6), hex(APPLE_NEW_TIPI_SCORE_6));
    }

    #[test]
    fn frames_relay() {
        let packet = category_relay(LOCAL, PHONE, 301);
        let dict = media_info("Unknown", "NO", LOCAL, "Mac", 301);
        assert_eq!(packet[..6], hex("04 00 04 00 10 00"));
        assert_eq!(packet[6..12], hex("FF EE DD CC BB AA"));
        assert_eq!(
            usize::from(u16::from_le_bytes([packet[12], packet[13]])),
            1 + dict.len()
        );
        assert_eq!(packet[14], 0x01);
        assert_eq!(packet[15..], dict);
    }

    #[test]
    fn call_relay_streams() {
        let packet = category_relay(LOCAL, PHONE, CALL);
        assert_eq!(packet[15..], media_info("NA", "YES", LOCAL, "Mac", CALL));
    }

    #[test]
    fn announcement_is_idle_media_info_then_new_tipi() {
        let [media, tipi] = announcement(LOCAL, PHONE);
        assert_eq!(media[15..], media_info("NA", "NO", LOCAL, "Mac", IDLE));
        assert_eq!(tipi[15..], new_tipi(LOCAL, "Mac", 6));
        assert_eq!(
            opack::read_dict(&tipi[15..])[4],
            ("nearbyAudioScore", opack::Value::Int(6))
        );
    }
}
