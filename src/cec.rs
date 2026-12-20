use crate::adapter::Adapter;
use std::{
    fs, io,
    time::{Duration, Instant},
};

const TV: u8 = 0;
const ALL: u8 = 15;
const EULE: u16 = 0x4000;
const APPLE_CACHE: &str = "/var/cache/eule-cec/apple-tv";

fn cached_apple() -> Option<(u8, u16)> {
    let [addr @ (4 | 8 | 11), hi, lo] = *fs::read(APPLE_CACHE).ok()?.as_slice() else {
        return None;
    };
    let pa = u16::from_be_bytes([hi, lo]);
    (!matches!(pa, 0 | 0xffff | EULE)).then_some((addr, pa))
}

pub struct Bus {
    pub usb: Adapter,
    la: u8,
    active: Option<u16>,
    tv_on: Option<bool>,
    apple: Option<(u8, u16)>,
    apple_awake: bool,
    names: [bool; 16],
    addresses: [Option<u16>; 16],
    retry: Option<(Instant, u8)>,
    ping: Instant,
}

impl Bus {
    pub fn open() -> io::Result<Self> {
        let mut usb = Adapter::open()?;
        let apple = cached_apple();
        let la = usb.claim(EULE, apple.map(|(addr, _)| addr))?;
        println!("VGM ready: playback address {la}, physical address 4.0.0.0");
        let mut bus = Self {
            usb,
            la,
            active: None,
            tv_on: None,
            apple,
            apple_awake: false,
            names: [false; 16],
            addresses: [None; 16],
            retry: None,
            ping: Instant::now(),
        };
        bus.restore_state()?;
        bus.report()?;
        bus.tx(TV, b"\x47Eule")?;
        if bus.tv_on.is_none() || (bus.active.is_none() && bus.tv_on == Some(true)) {
            bus.query()?;
        }
        if let Some((addr, pa)) = bus.apple {
            println!("Apple TV: {addr} at {pa:04x}");
        } else if bus.tv_on != Some(false) {
            bus.find_apple()?;
        }
        Ok(bus)
    }

    fn find_apple(&mut self) -> io::Result<()> {
        // Give each device time to answer before transmitting another request.
        // Overlapping replies on the Denon can truncate the name or address.
        for addr in [4, 8, 11] {
            if addr == self.la || self.apple.is_some() {
                continue;
            }
            let idx = addr as usize;
            if self.addresses[idx].is_none() {
                self.tx(addr, &[0x83])?;
                self.wait_for(500, |b| b.addresses[idx].is_some())?;
            }
            if !self.names[idx] && self.apple.is_none() {
                self.tx(addr, &[0x46])?;
                self.wait_for(600, |b| b.names[idx])?;
            }
        }
        Ok(())
    }

    fn tx(&mut self, to: u8, payload: &[u8]) -> io::Result<bool> {
        let mut frame = vec![self.la << 4 | to];
        frame.extend(payload);
        let ok = self.usb.send(&frame)?;
        println!("tx {frame:02x?}{}", if ok { "" } else { " NACK" });
        Ok(ok)
    }

    fn report(&mut self) -> io::Result<()> {
        let [a, b] = EULE.to_be_bytes();
        self.tx(ALL, &[0x84, a, b, 4])?;
        Ok(())
    }

    pub fn restore_state(&mut self) -> io::Result<()> {
        let [power, hi, lo, apple, a, b] = self.usb.state()?;
        let path = u16::from_be_bytes([hi, lo]);
        self.active = (path != 0xffff).then_some(path);
        self.tv_on = match power {
            0 => Some(true),
            1 | 3 => Some(false),
            _ => None,
        };
        self.retry = None;
        let pa = u16::from_be_bytes([a, b]);
        if matches!(apple, 4 | 8 | 11) && apple != self.la {
            let idx = apple as usize;
            self.names[idx] = true;
            if !matches!(pa, 0 | 0xffff | EULE) {
                self.addresses[idx] = Some(pa);
                self.discover(idx);
            }
        }
        let wake = self.usb.wake_reason()?;
        println!(
            "VGM state: TV power {power:02x}, active path {path:04x}, last USB wake request: {wake}"
        );
        Ok(())
    }

    fn query(&mut self) -> io::Result<()> {
        // Request Active Source is answered by the source, not the TV. Keep
        // our own claim only while we've continuously observed the bus.
        self.tv_on = None;
        self.retry = None;
        self.tx(ALL, &[0x85])?;
        self.wait_for(300, |_| false)?;
        self.tx(TV, &[0x8f])?;
        self.wait_for(450, |_| false)
    }

    fn wait_for(&mut self, ms: u64, done: impl Fn(&Self) -> bool) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(ms);
        loop {
            while let Some(frame) = self.usb.received.pop_front() {
                // A power status reply here describes the state before our
                // action. It must not put the host to sleep during activation.
                self.receive(&frame)?;
            }
            if done(self) || Instant::now() >= deadline {
                break;
            }
            self.usb
                .pump(deadline.saturating_duration_since(Instant::now()))?;
        }
        Ok(())
    }

    fn announce(&mut self) -> io::Result<()> {
        let [a, b] = EULE.to_be_bytes();
        self.tx(ALL, &[0x82, a, b])?;
        self.active = Some(EULE);
        Ok(())
    }

    pub fn activate(&mut self) -> io::Result<()> {
        let startup = self.retry;
        self.query()?;
        // LG restores its previous input, then Apple TV claims it again up to
        // 13 seconds later. A second controller must not cancel the window.
        self.retry = startup;
        if self.watching_eule() {
            return Ok(());
        }
        if self.tv_on != Some(true) {
            self.tx(TV, &[0x04])?;
            self.retry = Some((Instant::now() + Duration::from_secs(3), 5));
        }
        self.announce()
    }

    pub fn tick(&mut self) -> io::Result<()> {
        if let Some((at, left)) = self.retry
            && Instant::now() >= at
        {
            self.retry = (left > 1).then(|| (Instant::now() + Duration::from_secs(3), left - 1));
            // Only retry power for the first six seconds. Later checks cover
            // delayed input changes while the screen is already awake.
            let waking = left >= 4;
            if waking && self.tv_on != Some(true) {
                self.tx(TV, &[0x04])?;
            }
            if !self.watching_eule() && (waking || self.tv_on == Some(true)) {
                println!("Reasserting HDMI 4 during TV startup ({left} checks left)");
                self.announce()?;
            }
        }
        if self.ping.elapsed() >= Duration::from_secs(10) {
            self.usb.ping()?;
            self.ping = Instant::now();
        }
        Ok(())
    }

    fn watching_eule(&self) -> bool {
        self.active == Some(EULE) && self.tv_on == Some(true)
    }

    fn tv_off_or_elsewhere(&self) -> bool {
        self.tv_on == Some(false) || self.active.is_some_and(|pa| pa != EULE)
    }

    pub fn standby(&mut self) -> io::Result<()> {
        self.query()?;
        if self.tv_off_or_elsewhere() {
            return Ok(());
        }
        if self.active.is_none() {
            return Err(io::Error::other("active input unknown"));
        }
        // Some TVs only honor broadcast System Standby.
        for to in [TV, ALL, TV] {
            self.tv_on = None;
            self.tx(to, &[0x36])?;
            self.wait_for(500, |b| b.tv_on == Some(false))?;
            if self.tv_on.is_none() {
                self.tx(TV, &[0x8f])?;
                self.wait_for(450, |b| b.tv_on.is_some())?;
            }
            if self.tv_on == Some(false) {
                self.active = None;
                return Ok(());
            }
            if self.active.is_some_and(|pa| pa != EULE) {
                break;
            }
        }
        Err(io::Error::other("TV standby unconfirmed"))
    }

    pub fn handoff(&mut self) -> io::Result<()> {
        self.query()?;
        for _ in 0..2 {
            if self.apple.is_some() || self.tv_off_or_elsewhere() {
                break;
            }
            self.find_apple()?;
        }
        if self.tv_off_or_elsewhere() {
            return Ok(());
        }
        // After a restart nobody can answer Request Active Source for Eule.
        // An explicit handoff can still select Apple TV if the TV is awake.
        if self.active.is_none() && self.tv_on != Some(true) {
            return Err(io::Error::other("TV power and active input unknown"));
        }
        let (addr, pa) = self
            .apple
            .ok_or_else(|| io::Error::other("Apple TV address unknown"))?;
        let [hi, lo] = EULE.to_be_bytes();
        let previous = self.active;
        if previous == Some(EULE) {
            self.tx(TV, &[0x9d, hi, lo])?;
            self.active = None;
        }
        let result = self.switch_to_apple(addr, pa);
        if self.active.is_none() && self.tv_on != Some(false) {
            self.active = previous;
        }
        result
    }

    fn switch_to_apple(&mut self, addr: u8, pa: u16) -> io::Result<()> {
        let [a, b] = pa.to_be_bytes();
        for attempt in 0..3 {
            self.apple_awake = false;
            if attempt > 0 {
                self.tx(addr, &[0x8f])?;
                self.wait_for(450, |bus| bus.apple_awake || bus.active == Some(pa))?;
            }
            if self.active == Some(pa) {
                return Ok(());
            }
            if self.apple != Some((addr, pa))
                || self.tv_on == Some(false)
                || self.active.is_some_and(|p| p != EULE)
            {
                break;
            }
            if self.apple_awake {
                // An already awake Apple TV can ignore Set Stream Path.
                // Announce its route on its behalf, then require independent confirmation.
                let frame = [addr << 4 | ALL, 0x82, a, b];
                self.usb.send(&frame)?;
                println!("tx {frame:02x?} on behalf of Apple TV");
            } else {
                // Power On Function, never Power Toggle.
                if self.tx(addr, &[0x44, 0x6d])? {
                    self.tx(addr, &[0x45])?;
                }
                self.tx(ALL, &[0x86, a, b])?;
            }
            self.wait_for(900, |bus| bus.active == Some(pa))?;
            if self.active != Some(pa) {
                self.tx(ALL, &[0x85])?;
                self.wait_for(450, |bus| bus.active == Some(pa))?;
            }
            if self.active == Some(pa) {
                return Ok(());
            }
        }
        Err(io::Error::other("Apple TV handoff unconfirmed"))
    }

    fn forget_apple(&mut self) {
        self.apple = None;
        let _ = fs::remove_file(APPLE_CACHE);
    }

    fn discover(&mut self, source: usize) {
        let addr = source as u8;
        if !matches!(addr, 4 | 8 | 11) {
            return;
        }
        let Some(pa) = self.addresses[source] else {
            return;
        };
        if self.apple == Some((addr, pa)) {
            return;
        }
        if self.names[source] {
            self.apple = Some((addr, pa));
            println!("Apple TV: {addr} at {pa:04x}");
            let [hi, lo] = pa.to_be_bytes();
            if let Err(e) = fs::write(APPLE_CACHE, [addr, hi, lo]) {
                eprintln!("cannot cache Apple TV: {e}");
            }
        } else if self
            .apple
            .is_some_and(|(old, path)| addr == old || pa == path)
        {
            self.forget_apple();
        }
    }

    // True requests host suspend. Never infer standby from an input change.
    pub fn receive(&mut self, frame: &[u8]) -> io::Result<bool> {
        let src = frame[0] >> 4;
        let dst = frame[0] & 15;
        // The VGM also observes name replies sent to the TV.
        if src == self.la {
            return Ok(false);
        }
        // An Apple TV remote may put the TV in standby with a directed command.
        // Confirm TV power before acting on another player's request.
        if src != TV && matches!(dst, TV | ALL) && frame[1] == 0x36 {
            self.tx(TV, &[0x8f])?;
            return Ok(false);
        }
        if dst != ALL && dst != self.la && frame[1] != 0x47 {
            return Ok(false);
        }
        println!("rx {frame:02x?}");
        let idx = src as usize;
        match &frame[1..] {
            [0x82, a, b] | [0x81, a, b] | [0x80, _, _, a, b] | [0x86, a, b] if dst == ALL => {
                let pa = u16::from_be_bytes([*a, *b]);
                if pa == 0xffff {
                    return Ok(false);
                }
                self.active = Some(pa);
                self.tv_on = Some(true);
                if frame[1] == 0x82 && matches!(src, 4 | 8 | 11) && !matches!(pa, 0 | EULE) {
                    self.addresses[idx] = Some(pa);
                    self.discover(idx);
                    if self.apple.is_none() {
                        self.tx(src, &[0x46])?;
                    }
                }
                if frame[1] == 0x86 && pa == EULE {
                    self.announce()?;
                }
            }
            [0x85] if dst == ALL && self.watching_eule() => self.announce()?,
            [0x36] if src == TV => {
                let suspend = self.watching_eule();
                self.tv_on = Some(false);
                self.active = None;
                self.retry = None;
                return Ok(suspend);
            }
            [0x90, state] if self.apple.is_some_and(|(addr, _)| addr == src) => {
                self.apple_awake = *state == 0;
            }
            [0x90, state] if src == TV => {
                if matches!(*state, 1 | 3) && self.retry.is_none() && self.watching_eule() {
                    self.active = None;
                    self.tv_on = Some(false);
                    return Ok(true);
                }
                self.tv_on = match state {
                    0 => Some(true),
                    1 | 3 => Some(false),
                    _ => None,
                };
                if *state == 0 && self.retry.is_some() && self.active != Some(EULE) {
                    self.announce()?;
                }
                if *state == 1 && self.retry.is_none() {
                    self.active = None;
                }
            }
            [0x84, a, b, 4] => {
                let pa = u16::from_be_bytes([*a, *b]);
                if !matches!(pa, 0 | 0xffff | EULE) {
                    self.addresses[idx] = Some(pa);
                    self.discover(idx);
                }
            }
            // Partial OSD replies are common. Only a positive name match
            // identifies Apple TV. Route changes invalidate the cached pair.
            [0x47, name @ ..] if name.eq_ignore_ascii_case(b"Apple TV") => {
                self.names[idx] = true;
                self.discover(idx);
            }
            [0x83] if dst == self.la => self.report()?,
            [0x46] if dst == self.la => {
                self.tx(src, b"\x47Eule")?;
            }
            [0x8f] if dst == self.la => {
                self.tx(src, &[0x90, 0])?;
            }
            [0x9f] if dst == self.la => {
                self.tx(src, &[0x9e, 5])?;
            }
            [0x00, ..] => {}
            [op, ..] if dst == self.la && src != ALL => {
                self.tx(src, &[0, *op, 0])?;
            }
            _ => {}
        }
        Ok(false)
    }
}
