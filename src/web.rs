//! Local WebSocket adapter for the WebSekai/chuni-keyboard protocol.
//! The service is intentionally bound to loopback only.

use anyhow::{ensure, Context, Result};
use chuni_bridge_probe::{InputWriter, LedState, Snapshot};
use std::{
    collections::VecDeque,
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
};

pub const DEFAULT_PORT: u16 = 24_864;
const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HANDSHAKE: usize = 16 * 1024;
const MAX_FRAME: usize = 1024 * 1024;

struct Client {
    stream: TcpStream,
    handshake: Vec<u8>,
    frames: Vec<u8>,
    pending: VecDeque<PendingFrame>,
    pending_offset: usize,
    ready: bool,
    allowed_origin: Option<String>,
}

struct PendingFrame {
    data: Vec<u8>,
    is_input: bool,
}

enum Event {
    Led(LedState),
    Close,
}

impl Client {
    fn new(stream: TcpStream, allowed_origin: Option<&str>) -> Result<Self> {
        stream
            .set_nonblocking(true)
            .context("set WebSocket client nonblocking")?;
        Ok(Self {
            stream,
            handshake: Vec::new(),
            frames: Vec::new(),
            pending: VecDeque::new(),
            pending_offset: 0,
            ready: false,
            allowed_origin: allowed_origin.map(str::to_owned),
        })
    }

    fn poll(&mut self) -> Result<Vec<Event>> {
        let mut buf = [0_u8; 8192];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => return Ok(vec![Event::Close]),
                Ok(n) => {
                    if self.ready {
                        self.frames.extend_from_slice(&buf[..n]);
                    } else {
                        self.handshake.extend_from_slice(&buf[..n]);
                        ensure!(
                            self.handshake.len() <= MAX_HANDSHAKE,
                            "WebSocket handshake too large"
                        );
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if !self.ready {
            if let Some(end) = header_end(&self.handshake) {
                let request = String::from_utf8_lossy(&self.handshake[..end]);
                let request_line = request.lines().next().unwrap_or_default();
                let mut request_parts = request_line.split_ascii_whitespace();
                ensure!(
                    request_parts.next() == Some("GET")
                        && request_parts.next() == Some("/chuni")
                        && request_parts.next() == Some("HTTP/1.1")
                        && request_parts.next().is_none(),
                    "unexpected WebSocket request line"
                );
                let origin = request.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("Origin")
                        .then(|| value.trim())
                });
                if let Some(origin) = origin {
                    ensure!(
                        Some(origin) == self.allowed_origin.as_deref(),
                        "WebSocket Origin is not allowed"
                    );
                }
                let key = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("Sec-WebSocket-Key")
                            .then(|| value.trim().to_owned())
                    })
                    .ok_or_else(|| anyhow::anyhow!("missing Sec-WebSocket-Key"))?;
                let mut accept_input = key.into_bytes();
                accept_input.extend_from_slice(GUID);
                let accept = base64(&sha1(&accept_input));
                let response = format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
                self.queue(response.into_bytes());
                self.queue(frame(
                    1,
                    br#"{"type":"hello","version":"0.3.3","source":"chuniio-wine-bridge"}"#,
                ));
                self.ready = true;
                self.handshake.drain(..end + 4);
                self.frames.extend_from_slice(&self.handshake);
                self.handshake.clear();
            }
        }
        if !self.ready {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        while let Some((opcode, payload)) = take_frame(&mut self.frames)? {
            match opcode {
                1 => {}
                2 => {
                    if let Some(led) = parse_led(&payload) {
                        events.push(Event::Led(led));
                    }
                }
                8 => {
                    self.queue(frame(8, &payload));
                    events.push(Event::Close);
                    break;
                }
                9 => self.queue(frame(10, &payload)),
                10 => {}
                _ => {}
            }
        }
        Ok(events)
    }

    fn queue_input(&mut self, input: &Snapshot) {
        if !self.ready {
            return;
        }
        let mut payload = Vec::with_capacity(36);
        payload.extend_from_slice(&[1, input.air & 0x3f, input.buttons & 3, 0]);
        payload.extend_from_slice(&input.slider);
        for index in (0..self.pending.len()).rev() {
            if self.pending[index].is_input && (index != 0 || self.pending_offset == 0) {
                self.pending.remove(index);
            }
        }
        self.pending.push_back(PendingFrame {
            data: frame(2, &payload),
            is_input: true,
        });
    }

    fn queue(&mut self, data: Vec<u8>) {
        self.pending.push_back(PendingFrame {
            data,
            is_input: false,
        });
    }

    fn flush(&mut self) -> Result<()> {
        while let Some(pending) = self.pending.front() {
            if self.pending_offset == pending.data.len() {
                self.pending.pop_front();
                self.pending_offset = 0;
                continue;
            }
            match self.stream.write(&pending.data[self.pending_offset..]) {
                Ok(0) => anyhow::bail!("WebSocket client closed while writing"),
                Ok(n) => self.pending_offset += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

pub struct WebBridge {
    listener: TcpListener,
    clients: Vec<Client>,
    allowed_origin: Option<String>,
}

impl WebBridge {
    pub fn bind(port: u16, allowed_origin: Option<&str>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .with_context(|| format!("bind WebSocket bridge 127.0.0.1:{port}"))?;
        listener
            .set_nonblocking(true)
            .context("set WebSocket listener nonblocking")?;
        println!("web bridge listening ws://127.0.0.1:{port}/chuni");
        Ok(Self {
            listener,
            clients: Vec::new(),
            allowed_origin: allowed_origin.map(str::to_owned),
        })
    }

    pub fn poll(&mut self, input: &Snapshot, writer: &InputWriter) {
        loop {
            match self.listener.accept() {
                Ok((stream, peer)) => match Client::new(stream, self.allowed_origin.as_deref()) {
                    Ok(client) => {
                        println!("web bridge client connected peer={peer}");
                        self.clients.push(client);
                    }
                    Err(e) => eprintln!("web bridge client setup failed peer={peer}: {e:#}"),
                },
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("web bridge accept failed: {e}");
                    break;
                }
            }
        }
        let mut alive = Vec::with_capacity(self.clients.len());
        for mut client in self.clients.drain(..) {
            let mut closed = false;
            let result = client.poll().and_then(|events| {
                for event in events {
                    match event {
                        Event::Led(led) => writer.publish_led(&led),
                        Event::Close => closed = true,
                    }
                }
                if !closed {
                    client.queue_input(input);
                }
                client.flush()
            });
            if result.is_ok() && !closed {
                alive.push(client);
            } else if let Err(e) = result {
                eprintln!("web bridge client disconnected: {e:#}");
            }
        }
        self.clients = alive;
    }
}

fn header_end(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|x| x == b"\r\n\r\n")
}

fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    match payload.len() {
        0..=125 => out.push(payload.len() as u8),
        126..=65535 => {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        _ => {
            out.push(127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

fn take_frame(buffer: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>> {
    if buffer.len() < 2 {
        return Ok(None);
    }
    let first = buffer[0];
    let second = buffer[1];
    ensure!(
        first & 0x80 != 0,
        "fragmented WebSocket frames are unsupported"
    );
    ensure!(second & 0x80 != 0, "browser WebSocket frame was not masked");
    let opcode = first & 15;
    let marker = (second & 127) as usize;
    let mut offset = 2;
    let length = match marker {
        0..=125 => marker,
        126 => {
            if buffer.len() < offset + 2 {
                return Ok(None);
            }
            let n = u16::from_be_bytes([buffer[offset], buffer[offset + 1]]) as usize;
            offset += 2;
            n
        }
        127 => {
            if buffer.len() < offset + 8 {
                return Ok(None);
            }
            let n = u64::from_be_bytes(buffer[offset..offset + 8].try_into().unwrap());
            offset += 8;
            ensure!(n <= MAX_FRAME as u64, "WebSocket frame too large");
            n as usize
        }
        _ => unreachable!(),
    };
    ensure!(length <= MAX_FRAME, "WebSocket frame too large");
    if buffer.len() < offset + 4 + length {
        return Ok(None);
    }
    let mask = [
        buffer[offset],
        buffer[offset + 1],
        buffer[offset + 2],
        buffer[offset + 3],
    ];
    offset += 4;
    let mut payload = buffer[offset..offset + length].to_vec();
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte ^= mask[i & 3];
    }
    buffer.drain(..offset + length);
    Ok(Some((opcode, payload)))
}

fn parse_led(payload: &[u8]) -> Option<LedState> {
    // WebSekai sends [2][brightness][32 * 3 bytes]. Zone 31 is padding.
    if payload.len() != 98 || payload[0] != 2 {
        return None;
    }
    let brightness = payload[1] as u16;
    let mut led = LedState::default();
    for zone in 0..31 {
        for channel in 0..3 {
            let value = payload[2 + zone * 3 + channel] as u16;
            led.ground[zone * 3 + channel] = ((value * brightness + 127) / 255) as u8;
        }
    }
    Some(led)
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut message = data.to_vec();
    let bits = (message.len() as u64) * 8;
    message.push(128);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    let (blocks, remainder) = message.as_chunks::<64>();
    debug_assert!(remainder.is_empty());
    for block in blocks {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.into_iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, value) in h.into_iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&value.to_be_bytes());
    }
    out
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (a << 16) | (b << 8) | c;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sha1_empty_is_known_value() {
        assert_eq!(base64(&sha1(b"")), "2jmj7l5rSw0yVb/vlWAYkK/YBwk=");
    }
    #[test]
    fn websocket_upgrade_accept_matches_rfc_example() {
        let mut input = b"dGhlIHNhbXBsZSBub25jZQ==".to_vec();
        input.extend_from_slice(GUID);
        assert_eq!(base64(&sha1(&input)), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
    #[test]
    fn input_frame_has_expected_shape() {
        let f = frame(2, &[0; 36]);
        assert_eq!((&f[..2], f.len()), (&[0x82, 36][..], 38));
    }
    #[test]
    fn led_frame_applies_brightness_and_ignores_zone_31() {
        let mut payload = vec![2, 128];
        payload.extend((0..96).map(|n| n as u8));
        let led = parse_led(&payload).unwrap();
        assert_eq!(led.ground[0], 0);
        assert_eq!(led.ground[1], 1);
        assert_eq!(led.ground[2], 1);
        assert_eq!(&led.ground[93..96], &[0, 0, 0]);
        assert_eq!(parse_led(&payload[..97]), None);
    }
}
