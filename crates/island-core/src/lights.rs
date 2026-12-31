//! Philips Hue: finding the bridge, reading its rooms, lights and scenes, and what to send it. Pure: the network is the app's.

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
    /// The ids of its lights.
    pub lights: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Light {
    pub id: String,
    pub name: String,
    pub on: bool,
    /// `None` for what can only be switched (a plug).
    pub percent: Option<u8>,
    /// False when it is unplugged or switched off at the wall.
    pub reachable: bool,
}

/// What a switch or a slider acts on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Room(String),
    Light(String),
    Everything,
}

impl Target {
    /// Where its state is changed, after the key.
    pub fn path(&self) -> String {
        match self {
            Target::Room(id) => format!("groups/{id}/action"),
            Target::Light(id) => format!("lights/{id}/state"),
            // group 0 stands for every light of the bridge
            Target::Everything => "groups/0/action".into(),
        }
    }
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
    pub lights: Vec<Light>,
    pub scenes: Vec<Scene>,
}

impl Lights {
    pub fn lights_of<'a>(&'a self, room: &'a Room) -> impl Iterator<Item = &'a Light> {
        self.lights.iter().filter(|l| room.lights.contains(&l.id))
    }

    pub fn scenes_of<'a>(&'a self, room: &'a str) -> impl Iterator<Item = &'a Scene> {
        self.scenes.iter().filter(move |s| s.room == room)
    }

    /// Shows a change at once, before the bridge confirms it.
    pub fn set(&mut self, target: &Target, on: bool, percent: Option<u8>) {
        let members = match target {
            Target::Room(id) => self.rooms.iter().find(|r| r.id == *id).map(|r| r.lights.clone()).unwrap_or_default(),
            Target::Light(id) => vec![id.clone()],
            Target::Everything => self.lights.iter().map(|l| l.id.clone()).collect(),
        };
        for l in self.lights.iter_mut().filter(|l| l.reachable && members.contains(&l.id)) {
            l.on = on;
            l.percent = l.percent.map(|p| percent.unwrap_or(p));
        }
        // a light also changes the other rooms and zones it is in
        for r in &mut self.rooms {
            if r.lights.iter().any(|id| members.contains(id)) {
                r.on = self.lights.iter().any(|l| l.on && r.lights.contains(&l.id));
            }
            if *target == Target::Everything || matches!(target, Target::Room(id) if *id == r.id) {
                r.on = on;
                r.percent = percent.unwrap_or(r.percent);
            }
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
            lights: g["lights"].as_array().into_iter().flatten().filter_map(|l| l.as_str().map(str::to_string)).collect(),
        })
        .collect();
    out.sort_by_key(|r| (r.zone, r.name.to_lowercase()));
    Some(out)
}

/// Every light and plug of the bridge, by name.
pub fn lights(answer: &str) -> Option<Vec<Light>> {
    let v: Value = serde_json::from_str(answer).ok()?;
    let mut out: Vec<Light> = v
        .as_object()?
        .iter()
        .map(|(id, l)| Light {
            id: id.clone(),
            name: l["name"].as_str().unwrap_or_default().to_string(),
            // an unplugged light keeps its last state on the bridge
            on: l["state"]["on"] == true && l["state"]["reachable"] != false,
            percent: l["state"]["bri"].as_u64().map(percent_of),
            reachable: l["state"]["reachable"] != false,
        })
        .collect();
    out.sort_by_key(|l| l.name.to_lowercase());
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
        let mut l = home();
        l.set(&Target::Room("3".into()), true, Some(30));
        l.set(&Target::Room("nope".into()), true, None);
        assert_eq!((l.rooms[0].on, l.rooms[0].percent), (true, 30));
    }

    const LIGHTS: &str = r#"{
        "1":{"name":"Plafond","state":{"on":true,"bri":127,"reachable":true}},
        "2":{"name":"lampadaire","state":{"on":false,"bri":254,"reachable":true}},
        "3":{"name":"Prise","state":{"on":false,"reachable":true}},
        "4":{"name":"Cave","state":{"on":true,"bri":254,"reachable":false}}}"#;

    fn home() -> Lights {
        Lights { rooms: rooms(GROUPS).unwrap(), lights: lights(LIGHTS).unwrap(), ..Lights::default() }
    }

    fn lit(l: &Lights, room: &str) -> bool {
        l.rooms.iter().find(|r| r.name == room).unwrap().on
    }

    #[test]
    fn lights_are_listed_by_name_and_an_unplugged_one_is_not_lit() {
        let l = home();
        assert_eq!(l.lights.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["Cave", "lampadaire", "Plafond", "Prise"]);
        assert_eq!((l.lights[0].on, l.lights[0].reachable), (false, false));
        // a plug has no brightness
        assert_eq!((l.lights[2].percent, l.lights[3].percent), (Some(50), None));
        let salon = l.rooms.iter().find(|r| r.name == "Salon").unwrap();
        assert_eq!(l.lights_of(salon).map(|l| l.id.as_str()).collect::<Vec<_>>(), ["2", "1"]);
        assert_eq!(lights("[]"), None);
    }

    #[test]
    fn one_light_changes_every_room_it_is_in() {
        let mut l = home();
        l.set(&Target::Light("2".into()), true, Some(10));
        l.set(&Target::Light("1".into()), false, None);
        // the floor lamp still lights the living room, but not the zone it is not part of
        assert_eq!((lit(&l, "Salon"), lit(&l, "Étage")), (true, false));
        l.set(&Target::Light("2".into()), false, None);
        assert!(!lit(&l, "Salon"));
        assert_eq!(l.lights[1].percent, Some(10));
    }

    #[test]
    fn a_room_takes_its_lights_along_and_all_off_takes_everything() {
        let mut l = home();
        l.set(&Target::Room("1".into()), true, Some(40));
        assert!(l.lights.iter().filter(|l| ["1", "2"].contains(&l.id.as_str())).all(|l| l.on && l.percent == Some(40)));
        assert!(lit(&l, "Étage"));
        l.set(&Target::Everything, false, None);
        assert!(l.rooms.iter().all(|r| !r.on) && l.lights.iter().all(|l| !l.on));
    }

    #[test]
    fn each_target_has_its_own_address() {
        assert_eq!(Target::Room("3".into()).path(), "groups/3/action");
        assert_eq!(Target::Light("3".into()).path(), "lights/3/state");
        assert_eq!(Target::Everything.path(), "groups/0/action");
    }
}
