// Pulse-Eight USB serial framing, as implemented by impulse-cec on the VGM.
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    time::{Duration, Instant},
};

const GET_WAKE: u8 = 0x3d;
const GET_STATE: u8 = 0x3e;

pub struct Adapter {
    file: File,
    packet: Vec<u8>,
    escaped: bool,
    frame: Vec<u8>,
    pub received: VecDeque<Vec<u8>>,
    replies: VecDeque<Vec<u8>>,
}

impl Adapter {
    pub fn open() -> io::Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
            .open("/dev/eule-cec")?;
        file.try_lock()?;
        let fd = file.as_raw_fd();
        // Raw CDC, no terminal translations or flow control. Never touch 1200 baud (BOOTSEL).
        unsafe {
            let mut t = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut t) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut t);
            t.c_cflag &= !libc::CRTSCTS;
            t.c_cflag |= libc::CLOCAL | libc::CREAD;
            libc::cfsetspeed(&mut t, libc::B115200);
            if libc::tcsetattr(fd, libc::TCSAFLUSH, &t) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let mut adapter = Self {
            file,
            packet: vec![],
            escaped: false,
            frame: vec![],
            received: VecDeque::new(),
            replies: VecDeque::new(),
        };
        adapter.ping()?;
        Ok(adapter)
    }

    fn decode(&mut self, byte: u8) {
        match byte {
            0xff => {
                self.packet.clear();
                self.escaped = false;
            }
            0xfd => self.escaped = true,
            0xfe => {
                match self.packet.as_slice() {
                    [cmd, data] if matches!(cmd & 63, 5 | 6) => {
                        if cmd & 63 == 5 {
                            self.frame.clear();
                        } else if self.frame.is_empty() {
                            self.packet.clear();
                            return;
                        }
                        if self.frame.len() >= 16 {
                            self.frame.clear();
                            return;
                        }
                        self.frame.push(*data);
                        if cmd & 128 != 0 {
                            if self.frame.len() >= 2 && self.received.len() < 128 {
                                self.received.push_back(std::mem::take(&mut self.frame));
                            }
                            self.frame.clear();
                        }
                    }
                    [GET_STATE, ..] => {
                        // This snapshot supersedes older routing and power notifications.
                        // Frames following it in the same USB read must still be handled.
                        self.received
                            .retain(|f| !matches!(f[1], 0x36 | 0x80..=0x82 | 0x86 | 0x90 | 0x9d));
                        self.replies.push_back(std::mem::take(&mut self.packet));
                    }
                    [GET_WAKE | 8 | 9 | 0x10..=0x14, ..] => {
                        self.replies.push_back(std::mem::take(&mut self.packet))
                    }
                    _ => {}
                }
                self.packet.clear();
            }
            _ if self.packet.len() < 64 => {
                self.packet.push(if self.escaped {
                    byte.wrapping_add(3)
                } else {
                    byte
                });
                self.escaped = false;
            }
            _ => {}
        }
    }

    pub fn pump(&mut self, timeout: Duration) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        match unsafe { libc::poll(&mut fd, 1, timeout.as_millis() as i32) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => return Ok(()),
            _ => {}
        }
        let mut buf = [0; 512];
        let n = self.file.read(&mut buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        for &b in &buf[..n] {
            self.decode(b);
        }
        Ok(())
    }

    fn reply(&mut self, deadline: Instant) -> io::Result<Vec<u8>> {
        loop {
            if let Some(packet) = self.replies.pop_front() {
                return Ok(packet);
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.pump(deadline.saturating_duration_since(Instant::now()))?;
        }
    }

    fn request(&mut self, cmd: &[u8]) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0xff];
        for &b in cmd {
            if b >= 0xfd {
                bytes.extend([0xfd, b - 3]);
            } else {
                bytes.push(b);
            }
        }
        bytes.push(0xfe);
        self.file.write_all(&bytes)?;
        self.reply(Instant::now() + Duration::from_millis(450))
    }

    pub fn state(&mut self) -> io::Result<[u8; 6]> {
        match self.request(&[GET_STATE])?.as_slice() {
            &[GET_STATE, power, hi, lo, addr, a, b] => Ok([power, hi, lo, addr, a, b]),
            _ => Err(io::Error::other("invalid VGM state reply")),
        }
    }

    pub fn wake_reason(&mut self) -> io::Result<&'static str> {
        match self.request(&[GET_WAKE])?.as_slice() {
            [GET_WAKE, 0, 0] => Ok("none"),
            [GET_WAKE, 0x80, 0] => Ok("Routing Change"),
            [GET_WAKE, 0x86, 0] => Ok("Set Stream Path"),
            [GET_WAKE, 0x80, 1] => Ok("Routing Change during TV startup"),
            [GET_WAKE, 0x86, 1] => Ok("Set Stream Path during TV startup"),
            _ => Err(io::Error::other("invalid VGM wake reply")),
        }
    }

    fn command(&mut self, cmd: &[u8]) -> io::Result<()> {
        if self.request(cmd)?[0] != 8 {
            return Err(io::Error::other(format!("VGM rejected {cmd:02x?}")));
        }
        Ok(())
    }

    pub fn ping(&mut self) -> io::Result<()> {
        self.command(&[1])
    }
    fn mask(&mut self, mask: u16) -> io::Result<()> {
        let [hi, lo] = mask.to_be_bytes();
        self.command(&[10, hi, lo])
    }

    // Only a definite NACK means a logical address is available.
    pub fn send(&mut self, frame: &[u8]) -> io::Result<bool> {
        for attempt in 0..3 {
            self.command(&[0x0e, (frame[0] & 15 == 15) as u8])?;
            for (i, &byte) in frame.iter().enumerate() {
                self.command(&[if i + 1 == frame.len() { 12 } else { 11 }, byte])?;
            }
            match self.reply(Instant::now() + Duration::from_millis(1200))?[0] {
                0x10 => return Ok(true),
                0x12 => return Ok(false),
                0x11 | 0x13 | 0x14 if attempt < 2 => continue,
                code => return Err(io::Error::other(format!("CEC transmit failed: {code:02x}"))),
            }
        }
        unreachable!()
    }

    pub fn claim(&mut self, pa: u16, reserved: Option<u8>) -> io::Result<u8> {
        let [hi, lo] = pa.to_be_bytes();
        self.command(&[0x20, hi, lo])?;
        self.mask(0)?;
        // LG associated both 4 and 8 with Apple TV. Leave its last address
        // alone even when it sleeps through the allocation polls.
        for address in [11, 8, 4] {
            if Some(address) == reserved {
                continue;
            }
            let poll = [address * 17];
            if !self.send(&poll)? && !self.send(&poll)? {
                self.mask(1 << address)?;
                return Ok(address);
            }
        }
        Err(io::Error::other("no free unreserved CEC playback address"))
    }
}
