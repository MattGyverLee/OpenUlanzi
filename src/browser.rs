//! Switches to a browser tab already showing a URL instead of opening it again. Browsers don't tell
//! other programs what their background tabs show, so the companion extension in
//! `browser-extension/` connects to this local WebSocket, looks through the tabs and switches.
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::{Error, Message, WebSocket};

/// The extension has this port too.
pub const PORT: u16 = 47823;
/// The extension answers in milliseconds; past this the URL opens as if no tab had it.
const ANSWER: Duration = Duration::from_millis(400);
/// How long a connection listens to the extension before checking for questions again.
const POLL: Duration = Duration::from_millis(25);

/// A URL to look for, and where to send the title of the tab that had it.
type Ask = (String, Sender<Option<String>>);

/// One link per connected extension, so one per browser profile it is loaded in.
static LINKS: Mutex<Vec<(u64, Sender<Ask>)>> = Mutex::new(Vec::new());
static LISTENING: Once = Once::new();

/// Starts listening for the extension. Later calls do nothing.
pub fn listen() {
    LISTENING.call_once(|| {
        std::thread::spawn(accept);
    });
}

/// Files, apps and the like stay with whatever opens them.
pub fn is_web(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// What to open when no tab has it: a trailing `*`, which takes any tab on the site past that
/// point, is not part of the address.
pub fn address(target: &str) -> &str {
    target.trim().trim_end_matches('*')
}

pub fn connected() -> bool {
    !LINKS.lock().unwrap().is_empty()
}

/// The title of the tab that already showed `url` and is now its window's current tab.
pub fn switch_to(url: &str) -> Option<String> {
    let answers: Vec<_> = {
        let mut links = LINKS.lock().unwrap();
        let mut answers = Vec::new();
        links.retain(|(_, link)| {
            let (reply, answer) = mpsc::channel();
            let sent = link.send((url.trim().to_string(), reply)).is_ok();
            answers.extend(sent.then_some(answer));
            sent
        });
        answers
    };
    let deadline = Instant::now() + ANSWER;
    answers.iter().find_map(|answer| answer.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok().flatten())
}

fn accept() {
    let listener = match TcpListener::bind(("127.0.0.1", PORT)) {
        Ok(listener) => listener,
        Err(e) => return eprintln!("browser tabs: cannot listen on port {PORT}: {e}"),
    };
    for (id, stream) in listener.incoming().flatten().enumerate() {
        let id = id as u64;
        std::thread::spawn(move || {
            if let Err(e) = serve(id, stream) {
                eprintln!("browser extension disconnected: {e:#}");
            }
            LINKS.lock().unwrap().retain(|(link, _)| *link != id);
        });
    }
}

/// Web pages can reach localhost too, but only an extension's requests carry an extension origin.
fn from_extension(request: &Request, response: Response) -> Result<Response, ErrorResponse> {
    let origin = request.headers().get("Origin").and_then(|o| o.to_str().ok()).unwrap_or_default();
    if origin.starts_with("chrome-extension://") {
        return Ok(response);
    }
    let mut refused = ErrorResponse::new(None);
    *refused.status_mut() = StatusCode::FORBIDDEN;
    Err(refused)
}

/// The next text from the extension, or None when it said nothing this poll. Its keepalives come
/// through here too, and only need reading.
fn receive(socket: &mut WebSocket<TcpStream>) -> Result<Option<Value>> {
    match socket.read() {
        Ok(Message::Text(text)) => Ok(Some(serde_json::from_str(&text).unwrap_or_default())),
        Ok(Message::Close(_)) => Err(anyhow!("closed")),
        Ok(_) => Ok(None),
        Err(Error::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn serve(id: u64, stream: TcpStream) -> Result<()> {
    let mut socket = tungstenite::accept_hdr(stream, from_extension).map_err(|e| anyhow!("handshake: {e}"))?;
    socket.get_ref().set_read_timeout(Some(POLL))?;
    let (link, asks) = mpsc::channel::<Ask>();
    LINKS.lock().unwrap().push((id, link));
    let mut next = 0u64;
    loop {
        receive(&mut socket)?;
        let (url, reply) = match asks.try_recv() {
            Ok(ask) => ask,
            Err(TryRecvError::Empty) => continue,
            Err(TryRecvError::Disconnected) => return Ok(()),
        };
        next += 1;
        socket.send(Message::text(json!({ "id": next, "focus": url }).to_string()))?;
        let deadline = Instant::now() + ANSWER;
        let mut found = None;
        while Instant::now() < deadline {
            if let Some(answer) = receive(&mut socket)?.filter(|a| a["id"] == next) {
                found = (answer["found"] == true).then(|| answer["title"].as_str().unwrap_or_default().to_string());
                break;
            }
        }
        let _ = reply.send(found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_look_for_a_tab() {
        assert!(is_web("https://github.com"));
        assert!(is_web(" HTTP://example.com/a"));
        assert!(!is_web("notepad.exe"));
        assert!(!is_web("ms-settings:"));
        assert!(!is_web("C:\\https\\file.txt"));
    }

    #[test]
    fn a_wildcard_opens_the_address_before_it() {
        assert_eq!(address("https://open.spotify.com/*"), "https://open.spotify.com/");
        assert_eq!(address(" https://a.b/c "), "https://a.b/c");
    }

    fn client(origin: &str) -> tungstenite::Result<WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>> {
        use tungstenite::client::IntoClientRequest;
        let mut request = format!("ws://127.0.0.1:{PORT}").into_client_request().unwrap();
        request.headers_mut().insert("Origin", origin.parse().unwrap());
        tungstenite::connect(request).map(|(socket, _)| socket)
    }

    #[test]
    fn the_extension_finds_tabs_and_web_pages_are_turned_away() {
        listen();
        std::thread::sleep(Duration::from_millis(100));
        assert!(client("https://evil.example").is_err());
        assert_eq!(switch_to("https://a.b"), None, "no extension yet");

        let mut extension = client("chrome-extension://abc").unwrap();
        let tabs = std::thread::spawn(move || {
            for found in [true, false] {
                let ask: Value = serde_json::from_str(extension.read().unwrap().to_text().unwrap()).unwrap();
                extension.send(Message::text(json!({ "id": ask["id"], "found": found, "title": "Tab" }).to_string())).unwrap();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !connected() {
            assert!(Instant::now() < deadline, "is a running OpenUlanzi holding port {PORT}?");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(switch_to("https://a.b").as_deref(), Some("Tab"));
        assert_eq!(switch_to("https://c.d"), None);
        tabs.join().unwrap();
    }
}
