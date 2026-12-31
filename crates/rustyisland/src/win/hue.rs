//! Talks to the Philips Hue bridge on the local network, on its own thread. Nothing goes through the Hue cloud. The
//! bridge is asked only while the Lights tab is open; its key is kept in `%APPDATA%\rustyisland\hue.json`.

use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use island_core::lights::{self, Lights, Link, Pairing, Saved, Target};
use windows::Foundation::Uri;
use windows::Security::Cryptography::Certificates::ChainValidationResult;
use windows::Storage::Streams::UnicodeEncoding;
use windows::Web::Http::Filters::{HttpBaseProtocolFilter, HttpCacheReadBehavior};
use windows::Web::Http::{HttpClient, HttpStringContent};
use windows::core::{HSTRING, h};

use super::{Event, Tx};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HueCmd {
    /// The tab is being looked at: bring it up to date.
    Look,
    Pair,
    Switch { target: Target, on: bool },
    Dim { target: Target, percent: u8 },
    Scene { room: String, scene: String },
    /// Throw our key away.
    Forget,
}

/// The bridge handles about one room command per second and ten for single lights; a dragged slider sends far more.
const BETWEEN_ROOMS: Duration = Duration::from_millis(300);
const BETWEEN_LIGHTS: Duration = Duration::from_millis(120);
const PAIRING_TIME: Duration = Duration::from_secs(30);
const SCENES_EVERY: Duration = Duration::from_secs(60);
const RETRY_EVERY: Duration = Duration::from_secs(10);

fn saved_path() -> Option<PathBuf> {
    Some(crate::app::data_dir()?.join("hue.json"))
}

/// One command's worth of work: of a run of slider moves for the same room or light only the last one matters.
fn latest(first: HueCmd, rx: &Receiver<HueCmd>, later: &mut Option<HueCmd>) -> HueCmd {
    let mut cmd = first;
    while let Ok(next) = rx.try_recv() {
        match (&cmd, &next) {
            (_, HueCmd::Look) => {}
            (HueCmd::Look, _) => cmd = next,
            (HueCmd::Dim { target: a, .. }, HueCmd::Dim { target: b, .. }) if a == b => cmd = next,
            _ => {
                *later = Some(next);
                break;
            }
        }
    }
    cmd
}

struct Bridge {
    client: HttpClient,
}

impl Bridge {
    fn new() -> windows::core::Result<Self> {
        let filter = HttpBaseProtocolFilter::new()?;
        // The bridge signs its own certificate, for its id and not its address. The key only goes to a bridge whose id
        // is the saved one.
        let ignore = filter.IgnorableServerCertificateErrors()?;
        ignore.Append(ChainValidationResult::Untrusted)?;
        ignore.Append(ChainValidationResult::InvalidName)?;
        filter.SetAllowUI(false)?;
        filter.SetUseProxy(false)?;
        filter.CacheControl()?.SetReadBehavior(HttpCacheReadBehavior::NoCache)?;
        Ok(Self { client: HttpClient::Create(&filter)? })
    }

    fn uri(ip: &str, path: &str) -> windows::core::Result<Uri> {
        Uri::CreateUri(&HSTRING::from(format!("https://{ip}/api{path}")))
    }

    fn body(text: &str) -> windows::core::Result<HttpStringContent> {
        HttpStringContent::CreateFromStringWithEncodingAndMediaType(&HSTRING::from(text), UnicodeEncoding::Utf8, h!("application/json"))
    }

    fn get(&self, ip: &str, path: &str) -> windows::core::Result<String> {
        Ok(self.client.GetStringAsync(&Self::uri(ip, path)?)?.join()?.to_string())
    }

    fn post(&self, ip: &str, path: &str, text: &str) -> windows::core::Result<String> {
        let answer = self.client.PostAsync(&Self::uri(ip, path)?, &Self::body(text)?)?.join()?;
        Ok(answer.Content()?.ReadAsStringAsync()?.join()?.to_string())
    }

    fn put(&self, ip: &str, path: &str, text: &str) -> windows::core::Result<String> {
        let answer = self.client.PutAsync(&Self::uri(ip, path)?, &Self::body(text)?)?.join()?;
        Ok(answer.Content()?.ReadAsStringAsync()?.join()?.to_string())
    }

    /// `(id, address)` of the bridges that answer. Asked on every network of this PC: with virtual adapters around, the
    /// default one is often the wrong one.
    fn discover(&self) -> Vec<(String, String)> {
        let name = std::env::var("COMPUTERNAME").unwrap_or_default();
        let sockets: Vec<UdpSocket> = (name.as_str(), 0u16)
            .to_socket_addrs()
            .into_iter()
            .flatten()
            .filter(|a| a.is_ipv4())
            .filter_map(|a| {
                let s = UdpSocket::bind((a.ip(), 0)).ok()?;
                s.set_nonblocking(true).ok()?;
                s.send_to(&lights::mdns_query(), (Ipv4Addr::new(224, 0, 0, 251), 5353)).ok()?;
                Some(s)
            })
            .collect();
        let mut found: Vec<IpAddr> = Vec::new();
        let until = Instant::now() + Duration::from_millis(1500);
        let mut buf = [0u8; 4096];
        while Instant::now() < until {
            for s in &sockets {
                while let Ok((n, from)) = s.recv_from(&mut buf) {
                    if lights::is_hue_answer(&buf[..n]) && !found.contains(&from.ip()) {
                        found.push(from.ip());
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        found.iter().filter_map(|ip| Some((self.id_at(&ip.to_string())?, ip.to_string()))).collect()
    }

    fn id_at(&self, ip: &str) -> Option<String> {
        lights::bridge_id(&self.get(ip, "/0/config").ok()?)
    }
}

struct Worker {
    bridge: Bridge,
    tx: Tx,
    saved: Option<Saved>,
    /// A bridge that has not let us in yet.
    candidate: Option<(String, String)>,
    /// The saved address was seen to be the saved bridge since the program started.
    checked: bool,
    state: Lights,
    scenes_at: Option<Instant>,
    failed_at: Option<Instant>,
}

impl Worker {
    fn tell(&self) {
        self.tx.send(Event::Lights(self.state.clone()));
    }

    fn link(&mut self, link: Link) {
        self.state.link = link;
        self.tell();
    }

    fn save(&self) {
        let (Some(path), Some(saved)) = (saved_path(), &self.saved) else { return };
        let text = serde_json::to_string_pretty(saved).unwrap_or_default();
        if let Err(e) = std::fs::write(path, text) {
            super::log::log(&format!("hue: key not saved ({e})"));
        }
    }

    /// The saved bridge's address, looked for again when it moved. The key is not sent anywhere before the id matches.
    fn locate(&mut self) -> Option<Saved> {
        let mut saved = self.saved.clone()?;
        if self.checked {
            return Some(saved);
        }
        if self.bridge.id_at(&saved.ip).as_deref() != Some(saved.id.as_str()) {
            saved.ip = self.bridge.discover().into_iter().find(|(id, _)| *id == saved.id)?.1;
            self.saved = Some(saved.clone());
            self.save();
        }
        self.checked = true;
        Some(saved)
    }

    fn refresh(&mut self) {
        if self.failed_at.is_some_and(|t| t.elapsed() < RETRY_EVERY) {
            return;
        }
        self.failed_at = None;
        if self.saved.is_none() {
            if self.candidate.is_none() {
                self.candidate = self.bridge.discover().into_iter().next();
            }
            if self.candidate.is_none() {
                self.failed_at = Some(Instant::now());
            }
            let link = if self.candidate.is_some() { Link::NeedsPairing } else { Link::NotFound };
            if self.state.link != link {
                self.link(link);
            }
            return;
        }
        let Some(saved) = self.locate() else { return self.lost("not found") };
        let answer = match self.bridge.get(&saved.ip, &format!("/{}/groups", saved.key)) {
            Ok(a) => a,
            Err(e) => return self.lost(&e.to_string()),
        };
        if lights::key_refused(&answer) {
            super::log::log("hue: the bridge no longer accepts our key");
            self.candidate = Some((saved.id, saved.ip));
            self.saved = None;
            self.state = Lights::default();
            return self.link(Link::NeedsPairing);
        }
        let Some(rooms) = lights::rooms(&answer) else { return self.lost("unexpected answer") };
        self.state.rooms = rooms;
        match self.bridge.get(&saved.ip, &format!("/{}/lights", saved.key)) {
            Ok(a) => self.state.lights = lights::lights(&a).unwrap_or_default(),
            Err(e) => return self.lost(&e.to_string()),
        }
        if self.scenes_at.is_none_or(|t| t.elapsed() > SCENES_EVERY) {
            let scenes = self.bridge.get(&saved.ip, &format!("/{}/scenes", saved.key)).ok();
            if let Some(scenes) = scenes.as_deref().and_then(lights::scenes) {
                self.state.scenes = scenes;
                self.scenes_at = Some(Instant::now());
            }
        }
        self.state.link = Link::Ready;
        // told even when nothing changed: a view may have ignored the last report while its slider was moving
        self.tell();
    }

    fn lost(&mut self, why: &str) {
        super::log::log(&format!("hue: bridge unreachable ({why})"));
        self.checked = false;
        self.failed_at = Some(Instant::now());
        self.link(Link::Unreachable);
    }

    fn pair(&mut self) {
        let Some((id, ip)) = self.candidate.clone() else { return };
        self.link(Link::PressButton);
        let until = Instant::now() + PAIRING_TIME;
        while Instant::now() < until {
            match self.bridge.post(&ip, "", &lights::pair_body()).map(|a| lights::pairing(&a)) {
                Ok(Pairing::Key(key)) => {
                    self.saved = Some(Saved { id, ip, key });
                    self.save();
                    self.candidate = None;
                    self.checked = true;
                    super::log::log("hue: paired");
                    return self.refresh();
                }
                Ok(Pairing::Wait) => {}
                Ok(Pairing::Failed) => super::log::log("hue: the bridge answered something unexpected while pairing"),
                Err(e) => super::log::log(&format!("hue: pairing ({e})")),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        self.link(Link::NeedsPairing);
    }

    fn forget(&mut self) {
        if let Some(Err(e)) = saved_path().filter(|p| p.exists()).map(std::fs::remove_file) {
            super::log::log(&format!("hue: key not removed ({e})"));
        }
        self.saved = None;
        self.candidate = None;
        self.checked = false;
        self.scenes_at = None;
        self.failed_at = None;
        self.state = Lights::default();
        self.tell();
    }

    fn act(&mut self, target: &Target, body: &str) {
        let Some(saved) = self.locate() else { return self.lost("not found") };
        if let Err(e) = self.bridge.put(&saved.ip, &format!("/{}/{}", saved.key, target.path()), body) {
            self.lost(&e.to_string());
        }
    }

    fn run(&mut self, rx: &Receiver<HueCmd>) {
        let mut later = None;
        loop {
            let Some(first) = later.take().or_else(|| rx.recv().ok()) else { return };
            match latest(first, rx, &mut later) {
                HueCmd::Look => self.refresh(),
                HueCmd::Pair => {
                    self.pair();
                    // clicks made while waiting for the button mean nothing any more
                    while rx.try_recv().is_ok() {}
                }
                HueCmd::Switch { target, on } => {
                    self.state.set(&target, on, None);
                    self.act(&target, &lights::switch_body(on));
                }
                HueCmd::Dim { target, percent } => {
                    self.state.set(&target, true, Some(percent));
                    self.act(&target, &lights::dim_body(percent));
                    std::thread::sleep(if matches!(target, Target::Light(_)) { BETWEEN_LIGHTS } else { BETWEEN_ROOMS });
                }
                HueCmd::Forget => self.forget(),
                HueCmd::Scene { room, scene } => self.act(&Target::Room(room), &lights::scene_body(&scene)),
            }
        }
    }
}

pub fn spawn(tx: Tx) -> Sender<HueCmd> {
    let (cmd, rx) = channel();
    std::thread::spawn(move || {
        super::init_com();
        let bridge = match Bridge::new() {
            Ok(b) => b,
            Err(e) => return super::log::log(&format!("hue: no http client ({e})")),
        };
        let saved = saved_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|t| serde_json::from_str(&t).ok());
        Worker { bridge, tx, saved, candidate: None, checked: false, state: Lights::default(), scenes_at: None, failed_at: None }.run(&rx);
    });
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dim(room: &str, percent: u8) -> HueCmd {
        HueCmd::Dim { target: Target::Room(room.into()), percent }
    }

    #[test]
    fn a_dragged_slider_sends_only_its_last_position() {
        let (tx, rx) = channel();
        for c in [dim("1", 20), HueCmd::Look, dim("1", 30), dim("2", 5), dim("2", 6)] {
            tx.send(c).unwrap();
        }
        let mut later = None;
        assert_eq!(latest(dim("1", 10), &rx, &mut later), dim("1", 30));
        assert_eq!(later.take(), Some(dim("2", 5)));
        assert_eq!(latest(dim("2", 5), &rx, &mut later), dim("2", 6));
        assert_eq!(later, None);
    }

    /// Needs a real bridge on the network; changes nothing on it: `cargo test -p rustyisland -- --ignored hue`
    #[test]
    #[ignore]
    fn hue_bridge_is_found_and_keeps_strangers_out() {
        super::super::init_com();
        let b = Bridge::new().unwrap();
        let found = b.discover();
        assert!(!found.is_empty(), "no bridge answered");
        let answer = b.get(&found[0].1, "/not-a-key/groups").unwrap();
        assert!(lights::key_refused(&answer), "{answer}");
        assert_eq!(lights::pairing(&b.post(&found[0].1, "", &lights::pair_body()).unwrap()), Pairing::Wait);
    }
}
