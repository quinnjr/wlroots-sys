//! A client that speaks X11 to an Xwayland, with nothing but a socket.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

/// An X11 client with one window.
pub struct Client {
    pub x: UnixStream,
    pub root: u32,
    pub window: u32,
}

/// `XCB_ATOM_ATOM`.
const ATOM: u32 = 4;

impl Client {
    pub fn connect(display: &str) -> Self {
        let number = display.trim_start_matches(':');
        let mut x = UnixStream::connect(format!("/tmp/.X11-unix/X{number}")).expect("connect");
        x.write_all(&[b'l', 0, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .expect("send");
        let mut head = [0; 8];
        x.read_exact(&mut head).expect("setup");
        assert_eq!(head[0], 1, "refused");
        let mut setup = vec![0; usize::from(u16::from_le_bytes([head[6], head[7]])) * 4];
        x.read_exact(&mut setup).expect("setup");
        let vendor = usize::from(u16::from_le_bytes([setup[16], setup[17]]));
        let screen = 32 + vendor.next_multiple_of(4) + usize::from(setup[21]) * 8;
        Self {
            root: word(&setup, screen),
            window: word(&setup, 4) + 1,
            x,
        }
    }

    /// A request of this many words after the first.
    pub fn request(opcode: u8, detail: u8, words: &[u32]) -> Vec<u8> {
        let len = u16::try_from(words.len() + 1).expect("short");
        let mut bytes = vec![opcode, detail];
        bytes.extend(len.to_le_bytes());
        bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
        bytes
    }

    /// Send a request, and return the reply to it.
    pub fn ask(&mut self, request: &[u8]) -> Vec<u8> {
        self.x.write_all(request).expect("send");
        let mut reply = vec![0; 32];
        self.x.read_exact(&mut reply).expect("reply");
        assert_eq!(reply[0], 1, "an error or an event: {reply:?}");
        let mut rest = vec![0; word(&reply, 4) as usize * 4];
        self.x.read_exact(&mut rest).expect("reply");
        reply.extend(rest);
        reply
    }

    pub fn atom(&mut self, name: &str) -> u32 {
        let mut padded = name.as_bytes().to_vec();
        padded.resize(name.len().next_multiple_of(4), 0);
        let mut words = vec![u32::try_from(name.len()).expect("short")];
        words.extend(padded.chunks(4).map(|four| word(four, 0)));
        word(&self.ask(&Self::request(16, 0, &words)), 8)
    }

    pub fn create(&self) -> Vec<u8> {
        // 200 by 200, without a border, and with a background.
        let place = [0, 200 | 200 << 16, 1 << 16];
        let words = [&[self.window, self.root], &place[..], &[0, 2, 0xff_ffff]].concat();
        Self::request(1, 0, &words)
    }

    /// Ask for `states`, and for the window to be mapped.
    pub fn map_with(&mut self, states: &[&str]) -> Vec<u8> {
        let property = self.atom("_NET_WM_STATE");
        let states: Vec<u32> = states.iter().map(|state| self.atom(state)).collect();
        let count = u32::try_from(states.len()).expect("few");
        let head = [self.window, property, ATOM, 32, count];
        let mut bytes = Self::request(18, 0, &[&head[..], &states].concat());
        bytes.extend(Self::request(8, 0, &[self.window]));
        bytes
    }

    /// Set the window's `_MOTIF_WM_HINTS` to `hints`, or delete them.
    pub fn motif(&mut self, hints: Option<[u32; 5]>) -> Vec<u8> {
        let property = self.atom("_MOTIF_WM_HINTS");
        let Some(hints) = hints else {
            return Self::request(19, 0, &[self.window, property]);
        };
        let head = [self.window, property, property, 32, 5];
        Self::request(18, 0, &[&head[..], &hints].concat())
    }

    /// Unmap the window, and leave time for wlroots to delete the property on
    /// that, as a client has to.
    pub fn unmap(&mut self) {
        let unmap = Self::request(10, 0, &[self.window]);
        self.x.write_all(&unmap).expect("send");
        std::thread::sleep(Duration::from_millis(300));
    }

    /// Whether the window's property has `state`.
    pub fn has(&mut self, state: &str) -> bool {
        let (property, state) = (self.atom("_NET_WM_STATE"), self.atom(state));
        let reply = self.ask(&Self::request(20, 0, &[self.window, property, ATOM, 0, 64]));
        let count = word(&reply, 16) as usize;
        (0..count).any(|n| word(&reply, 32 + n * 4) == state)
    }
}

/// Whether there is an Xwayland to start.
fn is_installed() -> bool {
    let named = std::env::var_os("WLR_XWAYLAND").map(std::path::PathBuf::from);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).map(|dir| dir.join("Xwayland"));
    let usual = std::path::PathBuf::from("/usr/bin/Xwayland");
    named
        .into_iter()
        .chain(found)
        .chain([usual])
        .any(|file| file.is_file())
}

/// Have the test pass without a result, if that is all right here.
pub fn skip(why: &str) {
    let is_set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let installed = is_installed();
    assert!(
        !is_set("WLR_REQUIRE_XWAYLAND") && !(is_set("CI") && installed),
        "nothing was tested: {why} (Xwayland installed: {installed})"
    );
    // Not by `eprintln!`, which is only shown for a test that fails.
    let note = format!("\nSKIPPED, nothing was tested: {why} (Xwayland installed: {installed})\n");
    std::io::stderr().write_all(note.as_bytes()).expect("write");
}
