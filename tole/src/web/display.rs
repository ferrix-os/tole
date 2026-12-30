//! The other end of the window's Wayland connection when a page shows it:
//! a compositor of one client and no screen, in a thread. It gives the
//! window the size the viewer's page has, and is the clipboard between the
//! program and the browser. What it is asked for is read by the desktop's
//! own server library, so a program's own requests of the connection
//! (`Window::client`) get the answers a desktop gives.

use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use compositor_server::protocol::{core, cursor_shape, ext_data_control, layer_shell, xdg_shell};
use compositor_server::wire::{Fd, ObjectId};
use compositor_server::{Client, Event, Globals, Role};
use compositor_socket::Connection;

use super::{Input, Shared};

/// The most text taken from a program's copy.
const COPY_MAX: u64 = 4 << 20;

/// The types text is offered as, best first.
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"];

/// What the window asks of the thread.
#[derive(Debug)]
pub(super) enum Ask {
    /// Give the window this size.
    Size((u32, u32)),
    /// This is what a paste gives now; say when the program can know.
    Paste(String),
}

/// The thread, as the window has it.
#[derive(Debug)]
pub(super) struct Display {
    /// What it is asked.
    asks: Sender<Ask>,
    /// A byte wakes it; closed, it ends.
    wake: UnixStream,
}

impl Display {
    /// Start it, the window's first size `size`; answers the connection for
    /// the window.
    pub(super) fn start(
        size: (u32, u32),
        shared: Arc<Shared>,
    ) -> std::io::Result<(UnixStream, Self)> {
        let (ours, theirs) = UnixStream::pair()?;
        let (wake, woken) = UnixStream::pair()?;
        woken.set_nonblocking(true)?;
        let (asks, asked) = channel();
        let connection = Connection::new(ours)?;
        let _ = std::thread::Builder::new()
            .name("tole-display".to_owned())
            .spawn(move || {
                Server {
                    connection,
                    client: Client::new(globals()),
                    size,
                    shared,
                    title: String::new(),
                    selection: Selection::None,
                }
                .run(&asked, woken);
            })?;
        Ok((theirs, Display { asks, wake }))
    }

    /// Ask it.
    pub(super) fn ask(&self, ask: Ask) {
        if self.asks.send(ask).is_ok() {
            let _ = (&self.wake).write_all(b".");
        }
    }
}

/// What it offers.
fn globals() -> Globals {
    let mut globals = Globals::new();
    for (interface, version, role) in [
        (&core::WL_COMPOSITOR, 6, Role::Compositor),
        (&core::WL_SHM, 1, Role::Shm),
        (&core::WL_SEAT, 7, Role::Seat),
        (&core::WL_OUTPUT, 4, Role::Output),
        (&xdg_shell::XDG_WM_BASE, 6, Role::XdgWmBase),
        (&layer_shell::ZWLR_LAYER_SHELL_V1, 4, Role::LayerShell),
        (
            &cursor_shape::WP_CURSOR_SHAPE_MANAGER_V1,
            1,
            Role::CursorShapeManager,
        ),
        (
            &ext_data_control::EXT_DATA_CONTROL_MANAGER_V1,
            1,
            Role::DataControlManager(compositor_server::Flavour::Ext),
        ),
    ] {
        let _ = globals.add(interface, version, role);
    }
    globals
}

/// What a paste gives.
enum Selection {
    /// Nothing.
    None,
    /// What a viewer pasted.
    Text(Arc<str>),
    /// What the program copied, asked of its source.
    Source(ObjectId),
}

/// The thread's own.
struct Server {
    /// The bytes.
    connection: Connection,
    /// The program's objects.
    client: Client,
    /// The size the window has.
    size: (u32, u32),
    /// Where what it hears goes.
    shared: Arc<Shared>,
    /// The title as last told.
    title: String,
    /// What a paste gives.
    selection: Selection,
}

/// `fd`, to be closed.
fn own(fd: Fd) -> OwnedFd {
    // SAFETY: the server library hands each descriptor it was sent to
    // whoever takes its event, once, and keeps none itself.
    unsafe { OwnedFd::from_raw_fd(fd.0) }
}

impl Server {
    /// Serve the window until it or the page is gone.
    fn run(mut self, asked: &Receiver<Ask>, mut woken: UnixStream) {
        loop {
            self.flush();
            if self.client.is_finished() || !self.wait(&woken) {
                return;
            }
            match self.connection.receive() {
                Ok(_) | Err(compositor_socket::RecvError::WouldBlock) => {}
                Err(_) => return,
            }
            self.read();
            let mut bytes = [0_u8; 64];
            match woken.read(&mut bytes) {
                Ok(0) => return,
                _ => {
                    while let Ok(ask) = asked.try_recv() {
                        self.asked(ask);
                    }
                }
            }
        }
    }

    /// Wait for the window or the page; whether waiting works.
    fn wait(&self, woken: &UnixStream) -> bool {
        let writing = if self.connection.has_pending_writes() {
            libc::POLLOUT
        } else {
            0
        };
        let mut polled = [
            libc::pollfd {
                fd: self.connection.as_raw_fd(),
                events: libc::POLLIN | writing,
                revents: 0,
            },
            libc::pollfd {
                fd: woken.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: two entries of this array, live for the call, and both
        // descriptors open for it.
        let ready = unsafe { libc::poll(polled.as_mut_ptr(), 2, -1) };
        ready >= 0 || std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
    }

    /// Send what there is to say.
    fn flush(&mut self) {
        let out = self.client.take_outgoing();
        let sent = if out.bytes.is_empty() {
            self.connection.flush()
        } else {
            self.connection.send(&out.bytes, &out.descriptors)
        };
        let _ = sent;
    }

    /// Answer what the program sent.
    fn read(&mut self) {
        let fds = self.connection.fds();
        let used = self.client.read(self.connection.bytes(), &fds);
        let events = self.client.take_events();
        // The descriptors messages took are the ones their events carry;
        // one may be here before the message that names it.
        let taken = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    Event::PoolCreated { .. } | Event::DataControlPaste { .. }
                )
            })
            .count();
        self.connection.consume(used, taken);
        for event in events {
            self.event(event);
        }
        let title = self.client.toplevels().next().map(|(_, top)| &top.title);
        if let Some(title) = title.filter(|title| **title != self.title) {
            self.title.clone_from(title);
            let _ = self.shared.tell(Input::Title(self.title.clone()));
        }
    }

    /// Something the program did.
    fn event(&mut self, event: Event) {
        match event {
            Event::ToplevelCreated { toplevel, .. } => self.configure(toplevel),
            Event::LayerSurfaceCreated { layer_surface, .. } => {
                self.client
                    .configure_layer(layer_surface, self.size.0, self.size.1);
            }
            Event::SurfaceCommitted { surface, .. } => {
                self.client.fire_frame_callbacks(surface, 0);
            }
            // Nothing is drawn from memory: the page has elements.
            Event::PoolCreated { memory, .. } => drop(own(memory.fd)),
            Event::DataControlSelection {
                source,
                primary: false,
                mimes,
            } => self.copied(source, &mimes),
            Event::DataControlPaste {
                mime,
                fd,
                primary: false,
                ..
            } => match &self.selection {
                Selection::Text(text) => {
                    let (text, to) = (Arc::clone(text), own(fd));
                    let _ = std::thread::Builder::new()
                        .name("tole-paste".to_owned())
                        .spawn(move || std::fs::File::from(to).write_all(text.as_bytes()));
                }
                Selection::Source(source) => {
                    self.client.control_send(*source, &mime, fd);
                    self.flush();
                    drop(own(fd));
                }
                Selection::None => drop(own(fd)),
            },
            Event::DataControlPaste { fd, .. } => drop(own(fd)),
            _ => {}
        }
    }

    /// Give a window its size: all of the page, so that the program draws
    /// no edges to drag.
    fn configure(&mut self, toplevel: ObjectId) {
        let as_i32 = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
        // `xdg_toplevel.state`: maximized and activated.
        self.client
            .configure_toplevel(toplevel, as_i32(self.size.0), as_i32(self.size.1), &[1, 4]);
    }

    /// The program copied something: read it for the browser.
    fn copied(&mut self, source: Option<ObjectId>, mimes: &[String]) {
        if let Selection::Source(old) = self.selection
            && Some(old) != source
        {
            self.client.control_cancel(old);
        }
        self.selection = source.map_or(Selection::None, Selection::Source);
        self.client.control_offer_selection(false, mimes);
        let mime = TEXT.iter().find(|text| mimes.iter().any(|m| m == *text));
        let (Some(source), Some(mime)) = (source, mime) else {
            return;
        };
        let Ok((from, to)) = UnixStream::pair() else {
            return;
        };
        self.client.control_send(source, mime, Fd(to.as_raw_fd()));
        self.flush();
        drop(to);
        let shared = Arc::clone(&self.shared);
        let _ = std::thread::Builder::new()
            .name("tole-copy".to_owned())
            .spawn(move || {
                let mut bytes = Vec::new();
                let _ = from.set_read_timeout(Some(Duration::from_secs(5)));
                if from.take(COPY_MAX).read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let _ = shared.tell(Input::Copied(text));
                }
            });
    }

    /// The window asked for something.
    fn asked(&mut self, ask: Ask) {
        match ask {
            Ask::Size(size) => {
                self.size = size;
                let toplevels: Vec<ObjectId> = self.client.toplevels().map(|(id, _)| id).collect();
                for toplevel in toplevels {
                    self.configure(toplevel);
                }
            }
            Ask::Paste(text) => {
                if let Selection::Source(old) = self.selection {
                    self.client.control_cancel(old);
                }
                self.selection = Selection::Text(Arc::from(text));
                self.client
                    .control_offer_selection(false, &TEXT.map(str::to_owned));
                self.flush();
                let _ = self.shared.tell(Input::Pasted);
            }
        }
    }
}
