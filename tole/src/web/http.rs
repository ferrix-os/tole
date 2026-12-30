//! The page's server: HTTP/1.1 for the page, its fonts and its pictures,
//! and a WebSocket (RFC 6455) for each viewer. A thread for each
//! connection, few of them, each held to a time: this is one program's
//! window for a handful of people, not a web server.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::Duration;

use super::{Input, Out, Shared, files, lock};

/// The most connections at once.
const OPEN_MAX: usize = 128;

/// The longest request head.
const HEAD_MAX: usize = 16 << 10;

/// The longest message a viewer may send: a paste.
const MESSAGE_MAX: usize = 1 << 20;

/// How long a request, or an answer's reader, may take.
const PATIENCE: Duration = Duration::from_secs(10);

/// How often a viewer who says nothing is asked whether they are there, and
/// how long the answer may take.
const PING: Duration = Duration::from_secs(20);
/// The same.
const GONE: Duration = Duration::from_secs(60);

/// Take connections at `listener`, for as long as the program runs.
pub(super) fn serve(listener: TcpListener, shared: Arc<Shared>) {
    let _ = std::thread::Builder::new()
        .name("tole-web".to_owned())
        .spawn(move || {
            loop {
                let Ok((stream, _)) = listener.accept() else {
                    // No descriptor left, most likely: some may close.
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                if shared.open.fetch_add(1, Ordering::Relaxed) >= OPEN_MAX {
                    let _ = shared.open.fetch_sub(1, Ordering::Relaxed);
                    continue;
                }
                let theirs = Arc::clone(&shared);
                let started = std::thread::Builder::new()
                    .name("tole-viewer".to_owned())
                    .spawn(move || {
                        let _ = answer(stream, &theirs);
                        let _ = theirs.open.fetch_sub(1, Ordering::Relaxed);
                    });
                if started.is_err() {
                    let _ = shared.open.fetch_sub(1, Ordering::Relaxed);
                }
            }
        });
}

/// A request's head.
struct Request {
    /// Whether it is a `POST`, which only a file is.
    post: bool,
    /// The path, without its query.
    path: String,
    /// The query.
    query: String,
    /// The headers, their names in lower case.
    headers: HashMap<String, String>,
}

/// Read a request's head from `stream`; `None` for one not worth an answer.
fn request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let until = std::time::Instant::now() + PATIENCE;
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    // A byte at a time: what follows the head is a WebSocket's, and the
    // kernel keeps it.
    let mut from = std::io::BufReader::with_capacity(1, &mut *stream);
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= HEAD_MAX || std::time::Instant::now() > until {
            return Ok(None);
        }
        from.read_exact(&mut byte)?;
        head.extend_from_slice(&byte);
    }
    let Ok(head) = String::from_utf8(head) else {
        return Ok(None);
    };
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method @ ("GET" | "POST")), Some(target)) = (first.next(), first.next()) else {
        return Ok(None);
    };
    let post = method == "POST";
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    Ok(Some(Request {
        post,
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
    }))
}

/// Whether `a` is `b`, in a time that does not say where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |differ, (a, b)| differ | (a ^ b))
            == 0
}

/// Send an answer.
fn reply(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) -> std::io::Result<()> {
    // Nothing but the page's own files, no other page around it, and no
    // address of it told to anyone.
    let head = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Cross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
         img-src 'self' data:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; \
         base-uri 'none'; form-action 'none'\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.shutdown(Shutdown::Write)
}

/// Answer one connection.
fn answer(mut stream: TcpStream, shared: &Arc<Shared>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.set_write_timeout(Some(PATIENCE))?;
    stream.set_nodelay(true)?;
    let Some(request) = request(&mut stream)? else {
        return reply(&mut stream, "400 Bad Request", "", b"");
    };
    let header = |name: &str| request.headers.get(name).map_or("", String::as_str);
    let cookie = format!("tole-{}", shared.port);
    let given = request
        .query
        .split('&')
        .find_map(|part| part.strip_prefix("key="));
    if let Some(key) = given
        && same(key, &shared.key)
    {
        // The key leaves the address for a cookie no script can read.
        let secure = if header("x-forwarded-proto") == "https" {
            "; Secure"
        } else {
            ""
        };
        let headers = format!(
            "Set-Cookie: {cookie}={key}; Path=/; HttpOnly; SameSite=Strict{secure}\r\n\
             Cache-Control: no-store\r\nLocation: ./\r\n"
        );
        return reply(&mut stream, "303 See Other", &headers, b"");
    }
    let known = header("cookie")
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .any(|(name, value)| name == cookie && same(value, &shared.key));
    if !known {
        return reply(
            &mut stream,
            "403 Forbidden",
            "Content-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\n",
            "This window needs its key: open the address the program printed when it started.\n"
                .as_bytes(),
        );
    }
    let name = request.path.rsplit('/').next().unwrap_or("");
    // A page of another site can post here and open a WebSocket, and says
    // which it is.
    let origin = header("origin").split_once("://").map(|(_, host)| host);
    let ours = origin == Some(header("host"));
    if request.post {
        if !ours || name != "file" {
            return reply(&mut stream, "403 Forbidden", "", b"");
        }
        let length = header("content-length").parse().unwrap_or(u64::MAX);
        return file(stream, shared, &request.query, length);
    }
    let number = u64::from_str_radix(name, 16).ok();
    const KEEP: &str = "Cache-Control: private, max-age=31536000, immutable\r\n";
    const FRESH: &str = "Cache-Control: no-cache\r\n";
    if request.path.contains("/font/") {
        let font = number.and_then(|name| lock(&shared.fonts).get(&name).map(Arc::clone));
        let headers = format!("Content-Type: font/ttf\r\n{KEEP}");
        return match font {
            Some(font) => reply(&mut stream, "200 OK", &headers, &font),
            None => reply(&mut stream, "404 Not Found", "", b""),
        };
    }
    if request.path.contains("/img/") {
        let picture = number.and_then(|name| {
            lock(&shared.pictures)
                .iter()
                .find(|(had, _)| *had == name)
                .map(|(_, png)| Arc::clone(png))
        });
        let headers = format!("Content-Type: image/png\r\n{KEEP}");
        return match picture {
            Some(png) => reply(&mut stream, "200 OK", &headers, &png),
            None => reply(&mut stream, "404 Not Found", "", b""),
        };
    }
    if request.path.contains("/saved/") {
        let saved = number.and_then(|number| lock(&shared.saved).get(&number).cloned());
        let Some((file, saved)) = saved.and_then(|s| Some((File::open(&s.path).ok()?, s))) else {
            return reply(&mut stream, "404 Not Found", "", b"");
        };
        // As long as it was said to be, should the program write it now.
        let length = file.metadata()?.len();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename*=UTF-8''{}\r\nContent-Length: {}\r\n\
             Cache-Control: no-store\r\nConnection: close\r\n\
             X-Content-Type-Options: nosniff\r\n\r\n",
            files::escape(&saved.name),
            length
        );
        stream.write_all(head.as_bytes())?;
        let _ = std::io::copy(&mut file.take(length), &mut stream)?;
        return stream.shutdown(Shutdown::Write);
    }
    let (kind, body): (&str, &str) = match name {
        "" => ("text/html", include_str!("page.html")),
        "tole.js" => ("text/javascript", include_str!("page.js")),
        "tole.css" => ("text/css", include_str!("page.css")),
        "ws" => {
            let key = header("sec-websocket-key");
            if !ours || key.is_empty() {
                return reply(&mut stream, "403 Forbidden", "", b"");
            }
            let accept = accept(key);
            let head = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            stream.write_all(head.as_bytes())?;
            return viewer(stream, shared);
        }
        _ => return reply(&mut stream, "404 Not Found", "", b""),
    };
    let headers = format!("Content-Type: {kind}; charset=utf-8\r\n{FRESH}");
    reply(&mut stream, "200 OK", &headers, body.as_bytes())
}

/// Take the file a viewer chose, `length` long.
fn file(
    mut stream: TcpStream,
    shared: &Arc<Shared>,
    query: &str,
    length: u64,
) -> std::io::Result<()> {
    let of = |name: &str| {
        query
            .split('&')
            .filter_map(|part| part.split_once('='))
            .find(|(had, _)| *had == name)
            .map_or("", |(_, value)| value)
    };
    const SAID: &str = "Content-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\n";
    let number: Option<u64> = of("n").parse().ok();
    let asking = lock(&shared.asking).clone();
    let Some(asking) = asking.filter(|asking| Some(asking.number) == number) else {
        return reply(
            &mut stream,
            "409 Conflict",
            SAID,
            b"The program no longer asks for it.",
        );
    };
    if length > files::FILE_MAX {
        return reply(
            &mut stream,
            "413 Content Too Large",
            SAID,
            b"It is larger than 256 MB.",
        );
    }
    let name = files::unescape(of("name"));
    let taken = files::receive(
        &shared.places.sent,
        &name,
        &asking.accept,
        length,
        &mut stream,
    );
    match taken {
        Ok(Ok(path)) => {
            let _ = shared.tell(Input::File(asking.number, path));
            reply(&mut stream, "200 OK", SAID, b"")
        }
        Ok(Err(why)) => reply(
            &mut stream,
            "422 Unprocessable Content",
            SAID,
            why.as_bytes(),
        ),
        Err(error) => {
            let why = format!("It could not be kept: {error}");
            reply(
                &mut stream,
                "500 Internal Server Error",
                SAID,
                why.as_bytes(),
            )
        }
    }
}

/// A viewer's connection, until it ends.
fn viewer(mut stream: TcpStream, shared: &Arc<Shared>) -> std::io::Result<()> {
    let id = shared.viewers.fetch_add(1, Ordering::Relaxed) + 1;
    stream.set_read_timeout(Some(GONE))?;
    // More than a viewer is ever ahead by, and their pongs.
    let (to, from) = sync_channel(16);
    let writing = stream.try_clone()?;
    let _ = std::thread::Builder::new()
        .name("tole-send".to_owned())
        .spawn(move || {
            let _ = send(&writing, &from);
            let _ = writing.shutdown(Shutdown::Both);
        })?;
    let _ = shared.tell(Input::Joined(id, to.clone()));
    let ended = hear(&mut stream, shared, id, &to);
    let _ = shared.tell(Input::Left(id));
    let _ = stream.shutdown(Shutdown::Both);
    ended
}

/// Write what `from` gives, and a ping when that is nothing for a while.
fn send(mut stream: &TcpStream, from: &Receiver<Out>) -> std::io::Result<()> {
    loop {
        let (kind, bytes) = match from.recv_timeout(PING) {
            Ok(Out::Text(text)) => (1, text.into_bytes()),
            Ok(Out::Pong(bytes)) => (10, bytes),
            Ok(Out::Close) | Err(RecvTimeoutError::Disconnected) => (8, Vec::new()),
            Err(RecvTimeoutError::Timeout) => (9, Vec::new()),
        };
        let mut head = vec![0x80 | kind];
        match (u8::try_from(bytes.len()), u16::try_from(bytes.len())) {
            (Ok(length @ 0..=125), _) => head.push(length),
            (_, Ok(length)) => {
                head.push(126);
                head.extend(length.to_be_bytes());
            }
            _ => {
                head.push(127);
                head.extend((bytes.len() as u64).to_be_bytes());
            }
        }
        head.extend(bytes);
        stream.write_all(&head)?;
        if kind == 8 {
            return Ok(());
        }
    }
}

/// Hand what `id` says to the window, until they stop.
fn hear(
    stream: &mut TcpStream,
    shared: &Shared,
    id: u64,
    to: &SyncSender<Out>,
) -> std::io::Result<()> {
    let mut from = std::io::BufReader::new(stream);
    let mut message = Vec::new();
    loop {
        let mut head = [0_u8; 2];
        from.read_exact(&mut head)?;
        let [first, second] = head;
        let length = match second & 0x7f {
            126 => {
                let mut bytes = [0_u8; 2];
                from.read_exact(&mut bytes)?;
                u64::from(u16::from_be_bytes(bytes))
            }
            127 => {
                let mut bytes = [0_u8; 8];
                from.read_exact(&mut bytes)?;
                u64::from_be_bytes(bytes)
            }
            length => u64::from(length),
        };
        let length = usize::try_from(length).unwrap_or(usize::MAX);
        // A client's frames are masked, or it is no WebSocket client.
        if second & 0x80 == 0 || length.saturating_add(message.len()) > MESSAGE_MAX {
            return Ok(());
        }
        let mut mask = [0_u8; 4];
        from.read_exact(&mut mask)?;
        let mut bytes = vec![0_u8; length];
        from.read_exact(&mut bytes)?;
        for (byte, mask) in bytes.iter_mut().zip(mask.iter().cycle()) {
            *byte ^= mask;
        }
        match first & 0x0f {
            0 | 1 => {
                message.append(&mut bytes);
                if first & 0x80 != 0 {
                    let said = String::from_utf8_lossy(&message).into_owned();
                    message.clear();
                    if !shared.tell(Input::Said(id, said)) {
                        return Ok(());
                    }
                }
            }
            9 => {
                let _ = to.try_send(Out::Pong(bytes));
            }
            10 => {}
            _ => {
                let _ = to.try_send(Out::Close);
                return Ok(());
            }
        }
    }
}

/// `Sec-WebSocket-Accept` for a client's key.
fn accept(key: &str) -> String {
    base64(&sha1(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ))
}

/// SHA-1, which the WebSocket handshake asks for and which protects nothing
/// here: it shows that the server read the request.
fn sha1(text: &[u8]) -> [u8; 20] {
    let mut data = text.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend((text.len() as u64 * 8).to_be_bytes());
    let mut state = [
        0x6745_2301_u32,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    for block in data.as_chunks::<64>().0 {
        let mut words: Vec<u32> = block
            .as_chunks::<4>()
            .0
            .iter()
            .map(|word| u32::from_be_bytes(*word))
            .collect();
        for at in 16..80 {
            let of = |back: usize| words.get(at - back).copied().unwrap_or(0);
            words.push((of(3) ^ of(8) ^ of(14) ^ of(16)).rotate_left(1));
        }
        let [mut a, mut b, mut c, mut d, mut e] = state;
        for (at, word) in words.iter().enumerate() {
            let (f, k) = match at {
                0..20 => ((b & c) | (!b & d), 0x5a82_7999),
                20..40 => (b ^ c ^ d, 0x6ed9_eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let next = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, next);
        }
        for (held, new) in state.iter_mut().zip([a, b, c, d, e]) {
            *held = held.wrapping_add(new);
        }
    }
    let mut out = [0; 20];
    for (slot, byte) in out
        .iter_mut()
        .zip(state.iter().flat_map(|word| word.to_be_bytes()))
    {
        *slot = byte;
    }
    out
}

/// Base64, with its padding.
fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let three = chunk
            .iter()
            .chain([0, 0].iter())
            .take(3)
            .fold(0_u32, |all, byte| all << 8 | u32::from(*byte));
        for at in 0..4 {
            let digit = (three >> (18 - 6 * at)) & 63;
            let digit = DIGITS.get(digit as usize).copied().unwrap_or(b'=');
            out.push(if at > chunk.len() {
                '='
            } else {
                char::from(digit)
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_handshake_is_the_one_the_standard_gives() {
        // RFC 6455, 1.3; FIPS 180, one block and two.
        assert_eq!(
            accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
        assert_eq!(base64(&sha1(b"abc")), "qZk+NkcGgWq6PiVxeFDCbJzQ2J0=");
        let two = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(base64(&sha1(two)), "hJg+RBw70m66rkqh+VEp5eVGcPE=");
        assert_eq!(
            (base64(b"a"), base64(b"ab")),
            ("YQ==".into(), "YWI=".into())
        );
    }

    #[test]
    fn a_key_is_the_whole_key() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd") && !same("ab", "abc") && !same("", "a"));
    }
}
