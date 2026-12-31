//! Philips Hue: finding the bridge, reading its rooms and scenes, and what to send it. Pure: the network is the app's.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A room or zone of the bridge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub zone: bool,
    pub on: bool,
    /// 1 to 100, kept while the room is off.
    pub percent: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scene {
    pub id: String,
    pub name: String,
    pub room: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    /// Not looked for yet, or looking.
    #[default]
    Searching,
    NotFound,
    /// Found, but it has not let us in yet.
    NeedsPairing,
    /// Waiting for the bridge's button.
    PressButton,
    /// Paired, but it does not answer.
    Unreachable,
    Ready,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lights {
    pub link: Link,
    pub rooms: Vec<Room>,
    pub scenes: Vec<Scene>,
}

impl Lights {
    pub fn scenes_of<'a>(&'a self, room: &'a str) -> impl Iterator<Item = &'a Scene> {
        self.scenes.iter().filter(move |s| s.room == room)
    }

    /// Shows a change at once, before the bridge confirms it.
    pub fn set(&mut self, room: &str, on: bool, percent: Option<u8>) {
        if let Some(r) = self.rooms.iter_mut().find(|r| r.id == room) {
            r.on = on;
            r.percent = percent.unwrap_or(r.percent);
        }
    }
}

/// The bridge we were let into. `id` makes sure the key only ever goes to that same bridge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    pub id: String,
    pub ip: String,
    pub key: String,
}

/// The mDNS question "who offers `_hue._tcp.local`?", asking for the answer to come straight back to us.
pub fn mdns_query() -> Vec<u8> {
    let mut q = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["_hue", "_tcp", "local"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    // end of name, PTR, class IN with the unicast-answer bit
    q.extend_from_slice(&[0, 0, 12, 0x80, 1]);
    q
}

/// Whether a packet is an answer (not another program's question) about a Hue bridge.
pub fn is_hue_answer(packet: &[u8]) -> bool {
    packet.len() > 12 && packet[2] & 0x80 != 0 && packet.windows(5).any(|w| w == b"\x04_hue")
}

/// The bridge's id, from its public `/api/0/config`.
pub fn bridge_id(config: &str) -> Option<String> {
    let v: Value = serde_json::from_str(config).ok()?;
    v["bridgeid"].as_str().filter(|s| !s.is_empty()).map(str::to_ascii_uppercase)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pairing {
    Key(String),
    /// The button has not been pressed.
    Wait,
    Failed,
}

pub fn pairing(answer: &str) -> Pairing {
    let v: Value = serde_json::from_str(answer).unwrap_or_default();
    if let Some(key) = v[0]["success"]["username"].as_str() {
        return Pairing::Key(key.to_string());
    }
    if v[0]["error"]["type"] == 101 { Pairing::Wait } else { Pairing::Failed }
}

/// The bridge no longer knows our key (it was removed in the Hue app, or the bridge was reset).
pub fn key_refused(answer: &str) -> bool {
    serde_json::from_str::<Value>(answer).is_ok_and(|v| v[0]["error"]["type"] == 1)
}

/// Rooms first, then zones, each by name. `None` when this is not a list of groups.
pub fn rooms(answer: &str) -> Option<Vec<Room>> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let mut out: Vec<Room> = v
        .as_object()?
        .iter()
        .filter(|(_, g)| matches!(g["type"].as_str(), Some("Room" | "Zone")) && g["lights"].as_array().is_some_and(|l| !l.is_empty()))
        .map(|(id, g)| Room {
            id: id.clone(),
            name: g["name"].as_str().unwrap_or_default().to_string(),
            zone: g["type"] == "Zone",
            on: g["state"]["any_on"] == true,
            percent: percent_of(g["action"]["bri"].as_u64().unwrap_or(254)),
        })
        .collect();
    out.sort_by_key(|r| (r.zone, r.name.to_lowercase()));
    Some(out)
}

/// The scenes that belong to a room or zone, by name.
pub fn scenes(answer: &str) -> Option<Vec<Scene>> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let mut out: Vec<Scene> = v
        .as_object()?
        .iter()
        .filter_map(|(id, s)| Some(Scene { id: id.clone(), name: s["name"].as_str()?.to_string(), room: s["group"].as_str()?.to_string() }))
        .collect();
    out.sort_by_key(|s| s.name.to_lowercase());
    Some(out)
}

/// The bridge counts brightness from 1 to 254.
pub fn percent_of(bri: u64) -> u8 {
    ((bri.min(254) as f32 / 254.0 * 100.0).round() as u8).max(1)
}

pub fn bri_of(percent: u8) -> u8 {
    ((percent.min(100) as f32 / 100.0 * 254.0).round() as u8).max(1)
}

/// The group that stands for every light of the bridge.
pub const EVERYTHING: &str = "0";

pub fn switch_body(on: bool) -> String {
    json!({ "on": on }).to_string()
}

pub fn dim_body(percent: u8) -> String {
    json!({ "on": true, "bri": bri_of(percent) }).to_string()
}

pub fn scene_body(scene: &str) -> String {
    json!({ "scene": scene }).to_string()
}

pub fn pair_body() -> String {
    json!({ "devicetype": "rustyisland#windows" }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUPS: &str = r#"{
        "1":{"name":"Salon","type":"Room","lights":["1","2"],"state":{"all_on":false,"any_on":true},"action":{"on":true,"bri":127}},
        "2":{"name":"Étage","type":"Zone","lights":["1"],"state":{"any_on":false},"action":{"on":false,"bri":254}},
        "3":{"name":"bureau","type":"Room","lights":["3"],"state":{"any_on":false},"action":{"on":false}},
        "4":{"name":"Vide","type":"Room","lights":[],"state":{"any_on":false},"action":{}},
        "5":{"name":"TV","type":"Entertainment","lights":["1"],"state":{"any_on":true},"action":{}}}"#;

    #[test]
    fn rooms_come_before_zones_and_empty_ones_are_left_out() {
        let r = rooms(GROUPS).unwrap();
        assert_eq!(r.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["bureau", "Salon", "Étage"]);
        assert_eq!((r[1].on, r[1].percent), (true, 50));
        // a room of plugs has no brightness
        assert_eq!((r[0].on, r[0].percent), (false, 100));
    }

    #[test]
    fn an_error_is_not_a_list_of_rooms() {
        let refused = r#"[{"error":{"type":1,"address":"/groups","description":"unauthorized user"}}]"#;
        assert_eq!(rooms(refused), None);
        assert_eq!(scenes(refused), None);
        assert!(key_refused(refused));
        assert!(!key_refused(GROUPS));
        assert_eq!(rooms("<html>"), None);
    }

    #[test]
    fn scenes_without_a_room_are_left_out() {
        let l = Lights {
            scenes: scenes(r#"{"a":{"name":"Lecture","group":"1"},"b":{"name":"Détente","group":"1"},"c":{"name":"Vieux","lights":["1"]},"d":{"name":"Nuit","group":"3"}}"#).unwrap(),
            ..Lights::default()
        };
        assert_eq!(l.scenes_of("1").map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Détente", "Lecture"]);
    }

    #[test]
    fn pairing_waits_for_the_button() {
        assert_eq!(pairing(r#"[{"error":{"type":101,"description":"link button not pressed"}}]"#), Pairing::Wait);
        assert_eq!(pairing(r#"[{"success":{"username":"abc"}}]"#), Pairing::Key("abc".into()));
        assert_eq!(pairing("nonsense"), Pairing::Failed);
    }

    #[test]
    fn brightness_goes_there_and_back() {
        for p in 1..=100 {
            assert_eq!(percent_of(bri_of(p) as u64), p);
        }
        assert_eq!((bri_of(0), bri_of(100), percent_of(0)), (1, 254, 1));
    }

    #[test]
    fn only_an_answer_about_hue_counts() {
        let q = mdns_query();
        assert_eq!(&q[12..17], b"\x04_hue");
        assert!(!is_hue_answer(&q));
        let mut a = q.clone();
        a[2] = 0x84;
        assert!(is_hue_answer(&a));
        assert!(!is_hue_answer(b"\0\0\x84"));
    }

    #[test]
    fn bridge_ids_compare_whatever_their_case() {
        assert_eq!(bridge_id(r#"{"bridgeid":"001788fffe12ab"}"#).as_deref(), Some("001788FFFE12AB"));
        assert_eq!(bridge_id("{}"), None);
    }

    #[test]
    fn a_change_shows_at_once() {
        let mut l = Lights { rooms: rooms(GROUPS).unwrap(), ..Lights::default() };
        l.set("3", true, Some(30));
        l.set("nope", true, None);
        assert_eq!((l.rooms[0].on, l.rooms[0].percent), (true, 30));
    }
}
