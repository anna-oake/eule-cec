use crate::{Event, Sender, SleepClock};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

fn listen(file: File, slot: u8, tx: Sender) -> io::Result<()> {
    // Don't count the press used to power up as a second activation.
    let mut down = true;
    let mut pending = None;
    let mut grip = None;
    let mut online = false;
    let mut confirming = false;
    let mut stream = None;
    let mut disconnected = None;
    let opened = Instant::now();
    // A slot can go offline while the host is asleep, without a disconnect report.
    let mut clock = SleepClock::now();
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut report = Vec::with_capacity(64);
    'reports: loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        // hid_dump_report prints "report (size 54) (numbered) =  42 ...".
        let Some((size, data)) = line
            .strip_prefix("report (size ")
            .and_then(|line| line.split_once(") (numbered) = "))
        else {
            continue;
        };
        report.clear();
        for byte in data.split_ascii_whitespace() {
            let Ok(byte) = u8::from_str_radix(byte, 16) else {
                continue 'reports;
            };
            report.push(byte);
        }
        if size.parse::<usize>() != Ok(report.len()) {
            continue;
        }
        let report = report.as_slice();
        let now = Instant::now();
        if clock.resumed() {
            online = false;
            confirming = true;
            stream = None;
            disconnected = None;
            down = true;
            pending = None;
            grip = None;
        }
        if matches!(report, [0x79, 1]) {
            println!("puck slot {slot}: disconnected");
            online = false;
            stream = None;
            disconnected = Some(now);
            down = true;
            pending = None;
            grip = None;
            continue;
        }
        let connect = matches!(report, [0x79, 2]);
        let input = matches!(report, [0x42 | 0x45, _, _, _, _, _, ..]);
        // A resume can deliver a queued CONNECT or a burst of old HID reports.
        // Confirm this slot is still streaming before taking over the TV.
        if confirming {
            if !input {
                continue;
            }
            let (start, last) = stream.get_or_insert((now, now));
            if now.duration_since(*last) > Duration::from_millis(80) {
                *start = now;
            }
            *last = now;
            if now.duration_since(*start) < Duration::from_millis(200) {
                continue;
            }
        }
        if !online && (connect || input) {
            // A sleeping USB host may miss CONNECT. Ignore existing streams at
            // startup and short radio dropouts when the controller reconnects.
            online = true;
            let gap = Duration::from_secs(1);
            let new_session = confirming
                || disconnected.map_or(connect || opened.elapsed() >= gap, |at| {
                    now.duration_since(at) >= gap
                });
            println!(
                "puck slot {slot}: connected, resume stream={confirming}, activate={new_session}"
            );
            confirming = false;
            if new_session {
                tx.send(Event::Activate(now)).unwrap();
            }
        }
        match report {
            [0x42 | 0x45, _, a, b, c, d, ..] => {
                let steam = c & 1 != 0;
                // Digital buttons, excluding capacitive touch.
                let buttons = (*a, *b, c & 0xce, d & 0x0c);
                if steam && !down {
                    pending = Some(now);
                    grip = None;
                }
                if let Some(start) = pending {
                    let shortcut = match buttons {
                        (0, 0, 2, 0) => Some("suspend --full"), // upper left rear grip
                        (0x80, 0, 0, 0) => Some("suspend"),     // upper right rear grip
                        _ => None,
                    };
                    if steam && let Some(cmd) = shortcut {
                        if grip.is_none() {
                            grip = Some(cmd);
                            pending = Some(now);
                        } else if grip != shortcut {
                            pending = None;
                        } else if start.elapsed() >= Duration::from_millis(300) {
                            tx.send(Event::Shortcut(cmd, now)).unwrap();
                            pending = None;
                        }
                    } else if grip.is_some() || buttons != (0, 0, 0, 0) {
                        pending = None;
                    } else if !steam {
                        println!("puck slot {slot}: Steam {} ms", start.elapsed().as_millis());
                        tx.send(Event::Activate(now)).unwrap();
                        pending = None;
                    }
                }
                down = steam;
            }
            _ => {}
        }
    }
}

pub fn watch(tx: Sender) {
    let mut readers: HashMap<PathBuf, thread::JoinHandle<()>> = HashMap::new();
    loop {
        readers.retain(|_, t| !t.is_finished());
        for entry in fs::read_dir("/sys/bus/hid/devices")
            .into_iter()
            .flatten()
            .flatten()
        {
            // Opening hid-steam's hidraw client removes the kernel gamepad.
            // Observe the physical HID device before reports reach that client.
            let path = PathBuf::from("/sys/kernel/debug/hid")
                .join(entry.file_name())
                .join("events");
            if readers.contains_key(&path) || !entry.path().join("input").is_dir() {
                continue;
            }
            let Ok(info) = fs::read_to_string(entry.path().join("uevent")) else {
                continue;
            };
            if !info.lines().any(|l| l == "HID_ID=0003:000028DE:00001304") {
                continue;
            }
            let Some(slot) = info.lines().find_map(|l| {
                l.strip_prefix("HID_PHYS=")?
                    .rsplit_once("/input")?
                    .1
                    .parse::<u8>()
                    .ok()
            }) else {
                continue;
            };
            if !(2..=5).contains(&slot) {
                continue;
            }
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(e) => {
                    eprintln!("puck: cannot open {}: {e}", path.display());
                    continue;
                }
            };
            let sender = tx.clone();
            readers.insert(
                path,
                thread::spawn(move || {
                    if let Err(e) = listen(file, slot - 1, sender) {
                        eprintln!("puck: {e}");
                    }
                }),
            );
        }
        thread::sleep(Duration::from_secs(2));
    }
}
