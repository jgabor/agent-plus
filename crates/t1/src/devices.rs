//! The desktop's display and input devices, as a probe in a T1 guest uses
//! them: it draws a screen on the display, and reads what the host sends
//! the keyboard and the pointer.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;

/// The compositor's screen, which needs only `libc`.
#[path = "../../compositor/src/screen.rs"]
mod screen;

/// The compositor's input events, which a probe only parses.
#[path = "../../compositor/src/input.rs"]
#[expect(
    dead_code,
    unused_imports,
    reason = "a probe reads events, and doesn't handle them"
)]
mod input;

const CARD: &str = "/dev/dri/card0";
const INPUT: &str = "/dev/input";

/// Shows `screen`, XRGB8888 pixels row by row, on the display's scanout,
/// through the compositor's own dumb buffer, and flushes all of it.
pub fn draw(screen: &[u8]) -> Result<(), String> {
    Display::open()?.draw(screen)
}

/// Transfers `hints` over the off-scanout hint buffer before drawing and
/// flushing `screen`.
pub fn draw_with_hints(screen: &[u8], hints: &[u8]) -> Result<(), String> {
    let mut display = Display::open()?;
    display.send_hint_bytes(hints)?;
    display.draw(screen)
}

/// The display's scanout, through the compositor's own dumb buffer, for as
/// long as this is open.
pub struct Display(screen::Screen);

impl Display {
    pub fn open() -> Result<Display, String> {
        let shown =
            screen::Screen::open(Path::new(CARD)).map_err(|error| format!("{CARD}: {error}"))?;
        Ok(Display(shown))
    }

    /// Transfers raw hint bytes to the host GPU ahead of the next flush.
    pub fn send_hint_bytes(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0
            .send_hint_bytes(bytes)
            .map_err(|error| format!("hint transfer: {error}"))
    }

    /// Shows `screen`, XRGB8888 pixels row by row, and flushes all of it.
    pub fn draw(&mut self, screen: &[u8]) -> Result<(), String> {
        let (width, height) = (
            screen::SIZE.0.unsigned_abs() as usize,
            screen::SIZE.1.unsigned_abs() as usize,
        );
        let row = width * 4;
        if screen.len() != row * height {
            return Err(format!("the screen to draw holds {} bytes", screen.len()));
        }
        let stride = self.0.stride().unsigned_abs() as usize;
        let pixels = self.0.pixels();
        for (y, line) in screen.chunks_exact(row).enumerate() {
            pixels[y * stride..y * stride + row].copy_from_slice(line);
        }
        self.flush()
    }

    /// Flushes the whole screen, as it is, as a redraw does.
    pub fn flush(&self) -> Result<(), String> {
        (self.0)
            .flush(&[screen::Rect::SCREEN])
            .map_err(|error| format!("flush: {error}"))
    }
}

/// The keyboard and the pointer, open, each with the name it gives itself.
pub struct Devices(Vec<(String, File)>);

impl Devices {
    /// Opens every input device. Only an open device gets events.
    pub fn open() -> Result<Devices, String> {
        let mut devices = Vec::new();
        let entries = fs::read_dir(INPUT).map_err(|error| format!("{INPUT}: {error}"))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let is_event = (path.file_name().and_then(|name| name.to_str()))
                .is_some_and(|name| name.starts_with("event"));
            if is_event {
                let device = File::open(&path).map_err(|error| format!("{path:?}: {error}"))?;
                devices.push((name_of(&device)?, device));
            }
        }
        match devices.len() {
            2 => Ok(Devices(devices)),
            count => Err(format!("{INPUT} has {count} event devices")),
        }
    }

    /// Reads events until the devices have made `reports` reports, and
    /// returns each as a line: the device's name, and the event's type,
    /// code, and value.
    pub fn read(&self, reports: usize) -> Result<String, String> {
        let mut lines = String::new();
        let mut seen = 0;
        while seen < reports {
            let mut polled: Vec<libc::pollfd> = (self.0.iter())
                .map(|(_, device)| libc::pollfd {
                    fd: device.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect();
            // SAFETY: `polled` holds `len` entries, which the kernel writes.
            let ready =
                unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) };
            if ready < 0 {
                return Err(format!("poll: {}", io::Error::last_os_error()));
            }
            for ((name, device), polled) in self.0.iter().zip(&polled) {
                if polled.revents & libc::POLLIN == 0 {
                    continue;
                }
                let mut event = [0; input::EVENT];
                let mut device = device;
                device
                    .read_exact(&mut event)
                    .map_err(|error| format!("{name}: {error}"))?;
                for input::Event {
                    kind, code, value, ..
                } in input::Event::parse(&event)
                {
                    lines += &format!("{name} {kind} {code} {value}\n");
                    seen += usize::from(kind == input::EV_SYN && code == input::SYN_REPORT);
                }
            }
        }
        Ok(lines)
    }
}

/// The name an input device gives itself.
fn name_of(device: &File) -> Result<String, String> {
    let mut name = [0_u8; 64];
    // `EVIOCGNAME(64)`, which is `_IOC(_IOC_READ, 'E', 0x06, 64)`.
    let request: libc::c_ulong = 2 << 30 | (name.len() as libc::c_ulong) << 16 | 0x45 << 8 | 0x06;
    // SAFETY: the request writes at most the 64 bytes its number gives. Its
    // type differs between C libraries, and the kernel reads its bits.
    let len = unsafe { libc::ioctl(device.as_raw_fd(), request as _, name.as_mut_ptr()) };
    let len = usize::try_from(len).map_err(|_| io::Error::last_os_error().to_string())?;
    let name = &name[..len.min(name.len())];
    Ok(String::from_utf8_lossy(name.strip_suffix(&[0]).unwrap_or(name)).into_owned())
}
