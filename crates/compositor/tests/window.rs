//! A test client talks to the compositor on a socket of its own, with no
//! display on the host.
#![cfg(target_os = "linux")]

use compositor::{Request, Socket, WindowInfo};
use smithay::reexports::calloop::channel::{self, Sender};
use std::fs::{self, File};
use std::os::fd::AsFd;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::{process, thread};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

#[test]
fn a_client_maps_a_toplevel_with_a_shared_memory_buffer_and_the_compositor_lists_it() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("compositor-window");
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory).unwrap();
    // A socket address holds about 104 bytes, fewer than a deep checkout's
    // target directory needs, so the socket is reached through a short link.
    let link = PathBuf::from(format!("/tmp/compositor-window-{}", process::id()));
    let _ = fs::remove_file(&link);
    symlink(&directory, &link).unwrap();
    let path = link.join("wayland-0");
    let socket = Socket::bind(&path).unwrap();
    let (requests, channel) = channel::channel();
    let server = thread::spawn(move || socket.serve(channel));

    let connection = Connection::from_socket(UnixStream::connect(&path).unwrap()).unwrap();
    let (globals, mut queue) = registry_queue_init::<Client>(&connection).unwrap();
    let handle = queue.handle();
    let wl_compositor: WlCompositor = globals.bind(&handle, 1..=6, ()).unwrap();
    let shm: WlShm = globals.bind(&handle, 1..=1, ()).unwrap();
    let wm_base: XdgWmBase = globals.bind(&handle, 1..=6, ()).unwrap();
    let surface = wl_compositor.create_surface(&handle, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &handle, ());
    let toplevel = xdg_surface.get_toplevel(&handle, ());
    toplevel.set_title("probe".into());
    surface.commit();
    let mut client = Client::default();
    let serial = loop {
        if let Some(serial) = client.configured {
            break serial;
        }
        queue.blocking_dispatch(&mut client).unwrap();
    };
    // The compositor answered the first commit, so it has seen the toplevel,
    // which has no buffer yet.
    assert_eq!(windows(&requests), []);

    xdg_surface.ack_configure(serial);
    let (width, height) = (4, 4);
    let stride = width * 4;
    let size = stride * height;
    let pool_file = File::create_new(directory.join("pool")).unwrap();
    pool_file.set_len(u64::try_from(size).unwrap()).unwrap();
    let pool = shm.create_pool(pool_file.as_fd(), size, &handle, ());
    let buffer = pool.create_buffer(
        0,
        width,
        height,
        stride,
        wl_shm::Format::Argb8888,
        &handle,
        (),
    );
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    // The compositor handles a client's requests in order, so it has handled
    // the commit when it answers the round trip.
    queue.roundtrip(&mut client).unwrap();
    assert_eq!(
        windows(&requests),
        [WindowInfo {
            title: Some("probe".into()),
            size: (width, height),
        }]
    );

    drop(requests);
    server.join().unwrap().unwrap();
    fs::remove_file(&link).unwrap();
    fs::remove_dir_all(&directory).unwrap();
}

/// Asks the compositor for its windows, after everything it already has.
fn windows(requests: &Sender<Request>) -> Vec<WindowInfo> {
    let (reply, answer) = mpsc::channel();
    requests.send(Request::Windows(reply)).unwrap();
    answer.recv().unwrap()
}

#[derive(Default)]
struct Client {
    configured: Option<u32>,
}

impl Dispatch<WlRegistry, GlobalListContents> for Client {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for Client {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for Client {
    fn event(
        client: &mut Self,
        _: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            client.configured = Some(serial);
        }
    }
}

delegate_noop!(Client: WlCompositor);
delegate_noop!(Client: WlShmPool);
delegate_noop!(Client: ignore WlShm);
delegate_noop!(Client: ignore WlSurface);
delegate_noop!(Client: ignore WlBuffer);
delegate_noop!(Client: ignore XdgToplevel);
