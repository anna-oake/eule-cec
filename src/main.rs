mod adapter;
mod cec;
mod puck;

use cec::Bus;
use std::{
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime},
};

const SOCKET: &str = "/run/eule-cec/control";
type Sender = mpsc::Sender<Event>;
enum Event {
    Activate(Instant),
    Shortcut(&'static str, Instant),
    Control(String, UnixStream),
}

// Instant stops during Linux suspend. Comparing clocks also works for a
// blocked HID reader that gets no reports until the controller powers on.
struct SleepClock(SystemTime, Instant);

impl SleepClock {
    fn now() -> Self {
        Self(SystemTime::now(), Instant::now())
    }

    fn resumed(&mut self) -> bool {
        let last = std::mem::replace(self, Self::now());
        self.0
            .duration_since(last.0)
            .is_ok_and(|wall| wall > self.1.duration_since(last.1) + Duration::from_secs(1))
    }
}

fn controls(listener: UnixListener, tx: Sender) {
    for mut client in listener.incoming().flatten() {
        let _ = client.set_read_timeout(Some(Duration::from_secs(1)));
        let mut command = String::new();
        if (&mut client).take(32).read_to_string(&mut command).is_ok() && !command.is_empty() {
            tx.send(Event::Control(command, client)).unwrap();
        }
    }
}

fn request(command: &str) -> io::Result<()> {
    let mut socket = UnixStream::connect(SOCKET)?;
    socket.set_read_timeout(Some(Duration::from_secs(12)))?;
    socket.write_all(command.as_bytes())?;
    socket.shutdown(std::net::Shutdown::Write)?;
    let mut reply = String::new();
    socket.read_to_string(&mut reply)?;
    if reply != "ok" {
        return Err(io::Error::other(format!("request failed: {reply}")));
    }
    Ok(())
}

#[derive(Default)]
struct Host {
    suspending: Option<Instant>,
    pending_activation: Option<Instant>,
}

impl Host {
    fn suspend(&mut self) -> io::Result<()> {
        if self.suspending.is_none() {
            if !Command::new("systemctl")
                .args(["--no-block", "suspend"])
                .status()?
                .success()
            {
                return Err(io::Error::other("suspend request rejected"));
            }
            self.suspending = Some(Instant::now());
        }
        Ok(())
    }

    fn command(&mut self, cmd: &str, bus: &mut Option<Bus>) -> io::Result<()> {
        println!("command: {cmd}");
        match cmd {
            "activate" => bus
                .as_mut()
                .ok_or_else(|| io::Error::other("VGM disconnected"))?
                .activate(),
            "suspend" | "suspend --full" => {
                let bus = bus
                    .as_mut()
                    .ok_or_else(|| io::Error::other("VGM disconnected"))?;
                if cmd == "suspend --full" {
                    bus.standby()?;
                } else {
                    bus.handoff()?;
                }
                self.suspend()
            }
            _ => Err(io::Error::other("unknown command")),
        }
    }

    fn step(&mut self, bus: &mut Bus) -> io::Result<()> {
        while let Some(frame) = bus.usb.received.pop_front() {
            if bus.receive(&frame)? {
                if let Err(e) = self.suspend() {
                    eprintln!("{e}");
                }
            }
        }
        if self.suspending.is_none() {
            if let Some(at) = self.pending_activation.take()
                && at.elapsed() < Duration::from_secs(8)
            {
                bus.activate()?;
            }
            bus.tick()?;
        }
        Ok(())
    }
}

fn main() -> io::Result<()> {
    let mut args = env::args().skip(1);
    match (args.next().as_deref(), args.next().as_deref(), args.next()) {
        (None, None, None) => {}
        (Some("activate"), None, None) => return request("activate"),
        (Some("suspend"), None, None) => return request("suspend"),
        (Some("suspend"), Some("--full"), None) => return request("suspend --full"),
        _ => {
            return Err(io::Error::other(
                "usage: eule-cec [activate | suspend [--full]]",
            ));
        }
    }
    if UnixStream::connect(SOCKET).is_ok() {
        return Err(io::Error::other("eule-cec already running"));
    }
    let _ = fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET)?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o660))?;
    let (tx, rx) = mpsc::channel();
    let control_tx = tx.clone();
    thread::spawn(move || controls(listener, control_tx));
    thread::spawn(move || puck::watch(tx));
    let mut host = Host::default();
    let mut bus: Option<Bus> = None;
    let mut reconnect = Instant::now();
    let mut clock = SleepClock::now();
    loop {
        if let Some(b) = &mut bus {
            if let Err(e) = b.usb.pump(Duration::from_millis(25)) {
                eprintln!("VGM: {e}");
                bus = None;
            }
        } else {
            thread::sleep(Duration::from_millis(50));
        }
        if clock.resumed() {
            host = Host::default();
            if let Some(b) = &mut bus
                && let Err(e) = b.restore_state()
            {
                eprintln!("VGM resume: {e}");
                bus = None;
            }
        }
        if host
            .suspending
            .is_some_and(|at| at.elapsed() > Duration::from_secs(10))
        {
            host.suspending = None;
        }
        if bus.is_none() && Instant::now() >= reconnect {
            match Bus::open() {
                Ok(b) => bus = Some(b),
                Err(e) => eprintln!("cannot open VGM: {e}"),
            }
            reconnect = Instant::now() + Duration::from_secs(3);
        }
        for event in rx.try_iter() {
            match event {
                Event::Activate(at) => host.pending_activation = Some(at),
                Event::Shortcut(cmd, at) if at.elapsed() < Duration::from_secs(2) => {
                    if let Err(e) = host.command(cmd, &mut bus) {
                        eprintln!("{cmd}: {e}");
                    }
                }
                Event::Shortcut(..) => {}
                Event::Control(cmd, mut client) => {
                    let result = host.command(&cmd, &mut bus);
                    let reply = result
                        .err()
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "ok".into());
                    let _ = client.write_all(reply.as_bytes());
                }
            }
        }
        if let Some(b) = &mut bus {
            if let Err(e) = host.step(b) {
                eprintln!("VGM: {e}");
                bus = None;
            }
        }
    }
}
