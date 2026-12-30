//! The window as a web page (`docs/UI-FRAMEWORK.md` §4.14).
//!
//! A program run with `TOLE_WEB=127.0.0.1:8080` opens no window on a
//! desktop: it serves one page, which shows its window and sends back the
//! pointer and the keys. The program is not told and needs no change. What
//! the page shows are elements, not pictures: words are text in the fonts
//! they were shaped with, boxes are boxes, paths are SVG ([`scene`]).
//!
//! The tree, the layout and the program's state stay in the program, so
//! everyone who opens the page sees the same window, and closing the page
//! closes nothing. Each viewer has a page of its own here
//! ([`scene::Page`]) and is sent the steps from it to what the window
//! shows now, at the pace it says it drew the last ones, so a slow
//! viewer skips frames and holds up nobody.
//!
//! Who may see it: whoever has the key. It is `TOLE_WEB_KEY`, or one made
//! up at each start, and the address with the key in it is printed on
//! standard error; the page then keeps it as a cookie scripts cannot read.
//! It listens where `TOLE_WEB` says and speaks plain HTTP: for anything but
//! this machine it belongs behind a server that speaks TLS.

mod display;
mod files;
mod http;
mod scene;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use compositor_text::FaceId;
use compositor_toolkit::{Client, Event, Key, KeyboardEvent, Modifiers, PointerEvent, SurfaceId};

use crate::ui::Ui;
use crate::value::Color;

/// Buffer pixels to a logical one while a page shows the window: what text
/// is placed to, as on a screen of twice the density.
pub(crate) const SCALE: u32 = 2;

/// How many frames a viewer may be sent before it says it drew one.
const AHEAD: u32 = 2;

/// How many bytes of pictures are kept for viewers to fetch, beyond those
/// the window shows now.
const PICTURES_MAX: usize = 32 << 20;

/// How much viewers may have said that the program has not read yet.
const UNREAD_MAX: usize = 4096;

/// What a viewer's connection is given to send.
#[derive(Debug)]
pub(crate) enum Out {
    /// A message.
    Text(String),
    /// The answer to a ping.
    Pong(Vec<u8>),
    /// Good-bye.
    Close,
}

/// What reaches the window from the other threads.
#[derive(Debug)]
pub(crate) enum Input {
    /// A viewer opened the page.
    Joined(u64, SyncSender<Out>),
    /// One left.
    Left(u64),
    /// One said something.
    Said(u64, String),
    /// The program copied this.
    Copied(String),
    /// What a viewer pasted is the selection now.
    Pasted,
    /// The window's title.
    Title(String),
    /// The file asked for by this number is here.
    File(u64, std::path::PathBuf),
    /// The program wrote the file it saves for this viewer: its number and
    /// its name.
    Saved(u64, u64, String),
}

/// What the threads share.
pub(crate) struct Shared {
    /// The key a viewer must show.
    pub(crate) key: String,
    /// The port, which names the cookie: browsers share cookies between a
    /// host's ports.
    pub(crate) port: u16,
    /// What came for the window.
    inbox: Mutex<Vec<Input>>,
    /// Wakes the window's loop.
    waker: std::sync::OnceLock<compositor_toolkit::Waker>,
    /// The fonts viewers may fetch, by name.
    pub(crate) fonts: Mutex<HashMap<u64, Arc<[u8]>>>,
    /// The pictures they may, by name, the newest last.
    pub(crate) pictures: Mutex<VecDeque<(u64, Arc<Vec<u8>>)>>,
    /// The last number a viewer was given.
    pub(crate) viewers: AtomicU64,
    /// How many connections are open.
    pub(crate) open: AtomicUsize,
    /// The file asked for now.
    asking: Mutex<Option<files::Asking>>,
    /// The files saved, for viewers to fetch.
    saved: Mutex<HashMap<u64, files::Saved>>,
    /// Where files are put.
    places: files::Places,
}

impl std::fmt::Debug for Shared {
    /// Without the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// `mutex`, whatever became of who held it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// Hand `input` to the window; whether there was room.
    pub(crate) fn tell(&self, input: Input) -> bool {
        let mut inbox = lock(&self.inbox);
        if inbox.len() >= UNREAD_MAX && matches!(input, Input::Said(..)) {
            return false;
        }
        inbox.push(input);
        drop(inbox);
        if let Some(waker) = self.waker.get() {
            waker.wake();
        }
        true
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.places.saved);
    }
}

/// A file the program asks for.
#[derive(Debug)]
struct Asked {
    /// Which question it is.
    number: u64,
    /// What asks.
    request: crate::FileRequest,
    /// Whose browser is asked; 0 for nobody's yet.
    viewer: u64,
}

/// Someone looking at the page.
#[derive(Debug)]
struct Viewer {
    /// Their number.
    id: u64,
    /// Their connection.
    to: SyncSender<Out>,
    /// Their page as it was last sent.
    page: scene::Page,
    /// Which frame that was; 0 for none.
    at: u64,
    /// How many frames they have not said they drew.
    ahead: u32,
    /// The faces they were told of.
    faces: HashSet<usize>,
    /// The pointer's shape, the title and whether text is typed into, as
    /// they were last told.
    said: Option<(&'static str, String, bool)>,
    /// The size their page has.
    size: Option<(u32, u32)>,
}

/// A window's page.
#[derive(Debug)]
pub(crate) struct Web {
    /// What the threads share.
    shared: Arc<Shared>,
    /// The Wayland connection's other end.
    display: display::Display,
    /// The surface the page shows.
    surface: Option<SurfaceId>,
    /// Who looks.
    viewers: Vec<Viewer>,
    /// The window's elements now.
    nodes: Vec<scene::Node>,
    /// Which frame they are.
    frame: u64,
    /// What each face is, as a page is told it, by its index.
    faces: HashMap<usize, String>,
    /// The pointer's shape.
    cursor: &'static str,
    /// The window's title.
    title: String,
    /// Whether the keys go to a text field.
    typing: bool,
    /// What shows where nothing is drawn.
    background: Color,
    /// The window's size.
    size: (u32, u32),
    /// Where the pointer is.
    pointer: (f64, f64),
    /// The modifiers held.
    modifiers: Modifiers,
    /// Who did something last: the window has their size, and what the
    /// program copies is theirs.
    acting: u64,
    /// The file the program asks for.
    asked: Option<Asked>,
    /// How many it has asked for.
    questions: u64,
}

/// What `TOLE_WEB` asks for, if it asks for anything.
pub(crate) fn asked() -> Option<String> {
    std::env::var("TOLE_WEB").ok().filter(|at| !at.is_empty())
}

/// A word nobody can guess.
fn random_word() -> std::io::Result<String> {
    use std::io::Read as _;
    let mut bytes = [0_u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    }))
}

impl Web {
    /// Serve the page at `at`, and the connection the window's requests go
    /// over.
    ///
    /// # Errors
    ///
    /// The address is taken, or is not one.
    pub(crate) fn open(
        at: &str,
        (title, app_id): (&str, &str),
        size: (u32, u32),
        background: Color,
    ) -> std::io::Result<(Self, Client)> {
        // `:8080` and `8080` are this machine's.
        let at = match at.strip_prefix(':').unwrap_or(at) {
            port if port.parse::<u16>().is_ok() => format!("127.0.0.1:{port}"),
            _ => at.to_owned(),
        };
        let listener = std::net::TcpListener::bind(&at).map_err(|error| {
            std::io::Error::new(error.kind(), format!("TOLE_WEB={at}: {error}"))
        })?;
        let address = listener.local_addr()?;
        let key = match std::env::var("TOLE_WEB_KEY") {
            Ok(key) if !key.is_empty() => key,
            _ => random_word()?,
        };
        let shared = Arc::new(Shared {
            key,
            port: address.port(),
            inbox: Mutex::default(),
            waker: std::sync::OnceLock::new(),
            fonts: Mutex::default(),
            pictures: Mutex::default(),
            viewers: AtomicU64::new(0),
            open: AtomicUsize::new(0),
            asking: Mutex::default(),
            saved: Mutex::default(),
            places: files::Places::of(app_id, &random_word()?),
        });
        let (stream, display) = display::Display::start(size, Arc::clone(&shared))?;
        let mut client = Client::over(stream).map_err(std::io::Error::other)?;
        let _ = shared
            .waker
            .set(client.waker().map_err(std::io::Error::other)?);
        {
            use std::io::Write as _;
            let host = if address.ip().is_unspecified() {
                format!("localhost:{}", address.port())
            } else {
                address.to_string()
            };
            let _ = writeln!(
                std::io::stderr(),
                "tole: the window is at http://{host}/?key={}",
                shared.key
            );
        }
        http::serve(listener, Arc::clone(&shared));
        Ok((
            Web {
                shared,
                display,
                surface: None,
                viewers: Vec::new(),
                nodes: Vec::new(),
                frame: 0,
                faces: HashMap::new(),
                cursor: "default",
                title: title.to_owned(),
                typing: false,
                background,
                size,
                pointer: (0.0, 0.0),
                modifiers: Modifiers::from_mask(0),
                acting: 0,
                asked: None,
                questions: 0,
            },
            client,
        ))
    }

    /// The surface the page shows.
    pub(crate) fn shows(&mut self, surface: SurfaceId) {
        self.surface = Some(surface);
    }

    /// Whether anyone looks.
    pub(crate) fn watched(&self) -> bool {
        !self.viewers.is_empty()
    }

    /// Whether anyone is ready for a frame.
    pub(crate) fn ready(&self) -> bool {
        self.viewers.iter().any(|viewer| viewer.ahead < AHEAD)
    }

    /// The pointer looks like this from now on.
    pub(crate) fn cursor(&mut self, cursor: crate::Cursor) {
        self.cursor = match cursor {
            crate::Cursor::Default => "default",
            crate::Cursor::Pointer => "pointer",
            crate::Cursor::Text => "text",
            crate::Cursor::ColResize => "col-resize",
            crate::Cursor::RowResize => "row-resize",
        };
    }

    /// What the viewers did, as the desktop would have said it. `client`
    /// is asked for what it has first where the order between the two
    /// matters.
    pub(crate) fn events(&mut self, client: &mut Client, ui: &mut Ui) -> Vec<Event> {
        let inbox = std::mem::take(&mut *lock(&self.shared.inbox));
        let mut out = Vec::new();
        for input in inbox {
            match input {
                Input::Joined(id, to) => {
                    if self.viewers.is_empty()
                        && let Some(surface) = self.surface
                    {
                        out.push(Event::Keyboard(KeyboardEvent::Enter(surface)));
                    }
                    self.viewers.push(Viewer {
                        id,
                        to,
                        page: scene::Page::default(),
                        at: 0,
                        ahead: 0,
                        faces: HashSet::new(),
                        said: None,
                        size: None,
                    });
                }
                Input::Left(id) => self.left(id, &mut out),
                Input::Said(id, said) => match said.strip_prefix("c ") {
                    // They chose no file.
                    Some(number) => {
                        if let Some(asked) = self.asked.take_if(|asked| {
                            asked.viewer == id && number.parse() == Ok(asked.number)
                        }) {
                            *lock(&self.shared.asking) = None;
                            ui.file_cancelled(asked.request.item);
                        }
                    }
                    None => self.said(id, &said, &mut out),
                },
                Input::File(number, path) => {
                    if let Some(asked) = self.asked.take_if(|asked| asked.number == number) {
                        *lock(&self.shared.asking) = None;
                        ui.file_chosen(asked.request.item, &path.to_string_lossy());
                    }
                }
                Input::Saved(viewer, number, name) => {
                    let mut message = format!("{{\"save\":\"{number:016x}\",\"name\":");
                    scene::json(&name, &mut message);
                    message.push('}');
                    self.tell(viewer, message);
                }
                Input::Copied(text) => {
                    let mut message = "{\"copy\":".to_owned();
                    scene::json(&text, &mut message);
                    message.push('}');
                    self.tell(self.acting, message);
                }
                Input::Pasted => {
                    // The offer is on its way: heard before the key that
                    // asks for it.
                    out.extend(client.roundtrip().unwrap_or_default());
                    let held = std::mem::replace(&mut self.modifiers, control());
                    out.push(Event::Keyboard(KeyboardEvent::Modifiers(self.modifiers)));
                    self.key("v", "", (true, false), &mut out);
                    self.key("v", "", (false, false), &mut out);
                    self.modifiers = held;
                    out.push(Event::Keyboard(KeyboardEvent::Modifiers(held)));
                }
                Input::Title(title) => self.title = title,
            }
        }
        out
    }

    /// Send `id` a message, if they are there.
    fn tell(&self, id: u64, message: String) {
        if let Some(viewer) = self.viewers.iter().find(|viewer| viewer.id == id) {
            let _ = viewer.to.try_send(Out::Text(message));
        }
    }

    /// Ask a viewer for the file `ui` asks for, once.
    pub(crate) fn files(&mut self, ui: &mut Ui) {
        let request = ui.file_request();
        let item = |request: &crate::FileRequest| request.item;
        if self.asked.as_ref().map(|asked| item(&asked.request)) != request.as_ref().map(item) {
            // It no longer asks for the last one: the program closed it.
            if let Some(old) = self.asked.take() {
                self.tell(old.viewer, "{\"file\":0}".to_owned());
            }
            self.questions += 1;
            *lock(&self.shared.asking) = request.as_ref().map(|request| files::Asking {
                number: self.questions,
                accept: request.accept.to_string(),
            });
            self.asked = request.map(|request| Asked {
                number: self.questions,
                request,
                viewer: 0,
            });
        }
        let there = |id: u64| self.viewers.iter().any(|viewer| viewer.id == id);
        let Some(asked) = self.asked.as_ref().filter(|asked| !there(asked.viewer)) else {
            return;
        };
        let (number, request) = (asked.number, asked.request.clone());
        let Some(viewer) = (if there(self.acting) {
            Some(self.acting)
        } else {
            self.viewers.first().map(|viewer| viewer.id)
        }) else {
            return;
        };
        if request.saving {
            // Where it goes is the browser's to ask, once there is a file.
            self.asked = None;
            *lock(&self.shared.asking) = None;
            match files::save(&self.shared, viewer, &request.save_name) {
                Ok(path) => ui.file_chosen(request.item, &path.to_string_lossy()),
                Err(_) => ui.file_cancelled(request.item),
            }
            return;
        }
        if let Some(asked) = self.asked.as_mut() {
            asked.viewer = viewer;
        }
        let mut message = format!("{{\"file\":{number},\"title\":");
        scene::json(&request.title, &mut message);
        message.push_str(",\"accept\":");
        scene::json(&files::browser_accept(&request.accept), &mut message);
        message.push('}');
        self.tell(viewer, message);
    }

    /// `id` is gone.
    fn left(&mut self, id: u64, out: &mut Vec<Event>) {
        self.viewers.retain(|viewer| viewer.id != id);
        let Some(surface) = self.surface.filter(|_| self.viewers.is_empty()) else {
            return;
        };
        out.push(Event::Pointer(PointerEvent::Leave { surface }));
        out.push(Event::Keyboard(KeyboardEvent::Leave(surface)));
    }

    /// A key, down or up, repeated or not.
    fn key(&self, name: &str, text: &str, (pressed, repeat): (bool, bool), out: &mut Vec<Event>) {
        out.push(Event::Keyboard(KeyboardEvent::Key(Key {
            surface: self.surface,
            code: 0,
            keysym: keysym(name),
            text: text.to_owned(),
            plain: &[],
            consumed: 0,
            layout: None,
            pressed,
            repeat,
            modifiers: self.modifiers,
            serial: 0,
            time: 0,
        })));
    }

    /// `id` acts: the window takes their size if it has another's.
    fn acts(&mut self, id: u64) {
        self.acting = id;
        let size = self
            .viewers
            .iter()
            .find(|viewer| viewer.id == id)
            .and_then(|viewer| viewer.size);
        if let Some(size) = size.filter(|size| *size != self.size) {
            self.size = size;
            self.display.ask(display::Ask::Size(size));
        }
    }

    /// `id` said `said`: a letter for what, then its numbers, then, after a
    /// tab, its text.
    fn said(&mut self, id: u64, said: &str, out: &mut Vec<Event>) {
        let Some(surface) = self.surface else {
            return;
        };
        let (head, text) = said.split_once('\t').unwrap_or((said, ""));
        let mut words = head.split(' ');
        let what = words.next().unwrap_or("");
        let mut numbers = [0.0_f64; 3];
        for (slot, word) in numbers.iter_mut().zip(words) {
            *slot = word
                .parse()
                .ok()
                .filter(|n: &f64| n.is_finite())
                .unwrap_or(0.0);
        }
        let [a, b, c] = numbers;
        let held = |mask: f64, web: &mut Self, out: &mut Vec<Event>| {
            let modifiers = Modifiers::from_mask(mask as u32);
            if modifiers != web.modifiers {
                web.modifiers = modifiers;
                out.push(Event::Keyboard(KeyboardEvent::Modifiers(modifiers)));
            }
        };
        match what {
            // Drew a frame.
            "a" => {
                if let Some(viewer) = self.viewers.iter_mut().find(|v| v.id == id) {
                    viewer.ahead = viewer.ahead.saturating_sub(1);
                }
            }
            // Their page is this large.
            "s" => {
                let size = (a.clamp(64.0, 8192.0) as u32, b.clamp(64.0, 8192.0) as u32);
                if let Some(viewer) = self.viewers.iter_mut().find(|v| v.id == id) {
                    viewer.size = Some(size);
                }
                self.acts(id);
            }
            // The pointer moved.
            "m" => {
                held(c, self, out);
                self.pointer = (a, b);
                out.push(Event::Pointer(PointerEvent::Motion {
                    surface,
                    x: a,
                    y: b,
                }));
            }
            // A button went down or up, where the pointer is.
            "d" | "u" => {
                held(b, self, out);
                if what == "d" {
                    self.acts(id);
                }
                out.push(Event::Pointer(PointerEvent::Button {
                    surface,
                    x: self.pointer.0,
                    y: self.pointer.1,
                    // The browser's numbers, as evdev has the buttons.
                    button: match a as u32 {
                        0 => 0x110,
                        1 => 0x112,
                        2 => 0x111,
                        3 => 0x113,
                        _ => 0x114,
                    },
                    pressed: what == "d",
                    serial: 0,
                }));
            }
            // The wheel turned.
            "w" => {
                held(c, self, out);
                out.push(Event::Pointer(PointerEvent::Axis {
                    surface,
                    horizontal: a,
                    vertical: b,
                    discrete: (0, 0),
                }));
            }
            // The pointer left.
            "l" => out.push(Event::Pointer(PointerEvent::Leave { surface })),
            // A key: down or up, repeated, the modifiers; its name and text.
            "k" => {
                held(c, self, out);
                if a > 0.0 {
                    self.acts(id);
                }
                let (name, text) = text.split_once('\t').unwrap_or((text, ""));
                self.key(name, text, (a > 0.0, b > 0.0), out);
            }
            // The page has the keyboard, or lost it.
            "f" => {
                if a > 0.0 {
                    out.push(Event::Keyboard(KeyboardEvent::Enter(surface)));
                } else {
                    held(0.0, self, out);
                    out.push(Event::Keyboard(KeyboardEvent::Leave(surface)));
                }
            }
            // They paste.
            "p" => {
                self.acts(id);
                self.display.ask(display::Ask::Paste(text.to_owned()));
            }
            _ => {}
        }
    }

    /// The window as `ui` has it now, `size` large: what the viewers are
    /// sent next.
    pub(crate) fn draw(&mut self, ui: &mut Ui, size: (u32, u32)) {
        self.size = size;
        let scene = ui.scene_with_items();
        let mut used = scene::Used::default();
        self.nodes = scene::elements(&scene.ops, &scene.owners, SCALE as f32, &mut used);
        self.frame += 1;
        self.typing = ui
            .active_focus_item()
            .is_some_and(|item| ui.text_input(item).is_some());
        for face in used.faces {
            self.face(ui, face);
        }
        self.pictures(&used.images);
    }

    /// Make `face` one a page can be told of.
    fn face(&mut self, ui: &mut Ui, face: FaceId) {
        use std::hash::{Hash as _, Hasher as _};
        let index = face.index();
        if self.faces.contains_key(&index) {
            return;
        }
        let file = ui.text.fonts.file(face);
        let Some(info) = ui.text.fonts.info(face) else {
            return;
        };
        let mut hash = std::hash::DefaultHasher::new();
        (&info.path, info.index, &info.full_name).hash(&mut hash);
        let name = hash.finish();
        // A page can name a file and not a face in it: a collection's
        // faces after the first are asked of the viewer's own machine.
        let fetched = match file {
            Some((bytes, 0)) if !bytes.starts_with(b"ttcf") => {
                let _ = lock(&self.shared.fonts).insert(name, bytes);
                true
            }
            _ => false,
        };
        let mut told = format!("[{index},\"");
        if fetched {
            let _ = write!(told, "{name:016x}");
        }
        told.push_str("\",");
        scene::json(&info.full_name, &mut told);
        let (from, to) = info
            .variable_weight
            .unwrap_or_else(|| (f32::from(info.weight.0), f32::from(info.weight.0)));
        let _ = write!(told, ",\"{from} {to}\"]");
        let _ = self.faces.insert(index, told);
    }

    /// Have `images` where viewers can fetch them, and let go of the
    /// oldest others when there are too many.
    fn pictures(&self, images: &[(u64, crate::image::Image)]) {
        let mut kept = lock(&self.shared.pictures);
        for (name, image) in images {
            if let Some(at) = kept.iter().position(|(had, _)| had == name) {
                if let Some(had) = kept.remove(at) {
                    kept.push_back(had);
                }
                continue;
            }
            let (width, height) = image.size();
            let png = crate::png::encode(width, height, image.pixmap().data());
            kept.push_back((*name, Arc::new(png)));
        }
        let mut bytes: usize = kept.iter().map(|(_, png)| png.len()).sum();
        while bytes > PICTURES_MAX && kept.len() > images.len() {
            let Some((_, png)) = kept.pop_front() else {
                break;
            };
            bytes -= png.len();
        }
    }

    /// Send every viewer who is ready what their page lacks.
    pub(crate) fn send(&mut self) {
        let mut lost = Vec::new();
        for viewer in &mut self.viewers {
            if viewer.ahead >= AHEAD || self.frame == 0 {
                continue;
            }
            let now = (self.cursor, self.title.clone(), self.typing);
            if viewer.at == self.frame && viewer.said.as_ref() == Some(&now) {
                continue;
            }
            let first = viewer.at == 0;
            let steps = if viewer.at == self.frame {
                String::new()
            } else {
                viewer.page.turn_into(self.nodes.clone())
            };
            viewer.at = self.frame;
            if steps.is_empty() && viewer.said.as_ref() == Some(&now) {
                continue;
            }
            let mut message = "{\"f\":[".to_owned();
            let mut comma = "";
            for (index, face) in &self.faces {
                if viewer.faces.insert(*index) {
                    message.push_str(comma);
                    message.push_str(face);
                    comma = ",";
                }
            }
            let _ = write!(
                message,
                "],\"c\":\"{}\",\"e\":{},\"s\":[{},{}],\"t\":",
                self.cursor,
                u8::from(self.typing),
                self.size.0,
                self.size.1
            );
            scene::json(&self.title, &mut message);
            if first {
                let Color { r, g, b, .. } = self.background;
                let _ = write!(message, ",\"b\":\"#{r:02x}{g:02x}{b:02x}\"");
            }
            let _ = write!(message, ",\"o\":[{steps}]}}");
            viewer.said = Some(now);
            viewer.ahead += 1;
            if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
                viewer.to.try_send(Out::Text(message))
            {
                lost.push(viewer.id);
            }
        }
        // One who cannot be written to starts again with a new connection.
        self.viewers.retain(|viewer| !lost.contains(&viewer.id));
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        for viewer in &self.viewers {
            let _ = viewer.to.try_send(Out::Close);
        }
    }
}

/// Control held, and nothing else.
fn control() -> Modifiers {
    Modifiers::from_mask(1 << 2)
}

/// The printable ASCII characters that are their own keysym's name, and
/// the punctuation, whose names are words.
const PLAIN: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// The browser's names of keys and characters, and xkb's.
const NAMES: [(&str, &str); 72] = [
    ("Enter", "Return"),
    ("Backspace", "BackSpace"),
    ("Delete", "Delete"),
    ("Insert", "Insert"),
    ("Tab", "Tab"),
    ("Escape", "Escape"),
    ("ArrowLeft", "Left"),
    ("ArrowRight", "Right"),
    ("ArrowUp", "Up"),
    ("ArrowDown", "Down"),
    ("Home", "Home"),
    ("End", "End"),
    ("PageUp", "Prior"),
    ("PageDown", "Next"),
    ("ContextMenu", "Menu"),
    ("Shift", "Shift_L"),
    ("Control", "Control_L"),
    ("Alt", "Alt_L"),
    ("AltGraph", "ISO_Level3_Shift"),
    ("Meta", "Super_L"),
    ("CapsLock", "Caps_Lock"),
    ("NumLock", "Num_Lock"),
    ("Pause", "Pause"),
    ("PrintScreen", "Print"),
    ("F1", "F1"),
    ("F2", "F2"),
    ("F3", "F3"),
    ("F4", "F4"),
    ("F5", "F5"),
    ("F6", "F6"),
    ("F7", "F7"),
    ("F8", "F8"),
    ("F9", "F9"),
    ("F10", "F10"),
    ("F11", "F11"),
    ("F12", "F12"),
    (" ", "space"),
    ("!", "exclam"),
    ("\"", "quotedbl"),
    ("#", "numbersign"),
    ("$", "dollar"),
    ("%", "percent"),
    ("&", "ampersand"),
    ("'", "apostrophe"),
    ("(", "parenleft"),
    (")", "parenright"),
    ("*", "asterisk"),
    ("+", "plus"),
    (",", "comma"),
    ("-", "minus"),
    (".", "period"),
    ("/", "slash"),
    (":", "colon"),
    (";", "semicolon"),
    ("<", "less"),
    ("=", "equal"),
    (">", "greater"),
    ("?", "question"),
    ("@", "at"),
    ("[", "bracketleft"),
    ("\\", "backslash"),
    ("]", "bracketright"),
    ("^", "asciicircum"),
    ("_", "underscore"),
    ("`", "grave"),
    ("{", "braceleft"),
    ("|", "bar"),
    ("}", "braceright"),
    ("~", "asciitilde"),
    ("ä", "adiaeresis"),
    ("ö", "odiaeresis"),
    ("ü", "udiaeresis"),
];

/// The keysym's name of the key the browser calls `key`, where it has one
/// a program is likely to ask for; the text it types comes beside it.
fn keysym(key: &str) -> Option<&'static str> {
    if let Some(at) = PLAIN.find(key).filter(|_| key.len() == 1) {
        return PLAIN.get(at..=at);
    }
    NAMES
        .iter()
        .find(|(browser, _)| *browser == key)
        .map(|(_, xkb)| *xkb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_have_the_names_xkb_gives_them() {
        assert_eq!(keysym("a"), Some("a"));
        assert_eq!(keysym("Z"), Some("Z"));
        assert_eq!(keysym("ArrowUp"), Some("Up"));
        assert_eq!(keysym(" "), Some("space"));
        assert_eq!(keysym("ab"), None);
        assert_eq!(keysym(""), None);
        assert_eq!(keysym("é"), None);
        assert!(control().control);
    }
}
