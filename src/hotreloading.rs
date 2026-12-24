use std::{
    net::{SocketAddr, TcpListener},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use color_eyre::Result;
use tungstenite::{accept, Message};

/// Tried first; any free port is used if it's taken
const PREFERRED_PORT: u16 = 2794;

/// Identifies the build a page belongs to, and where to ask for the latest one
#[derive(Clone, Copy, Debug)]
pub struct PageReload {
    pub build: u64,
    pub port: u16,
}

impl PageReload {
    /// Reconnects when the connection drops, and reloads once the server has a different build
    pub fn script(&self) -> String {
        let Self { build, port } = self;
        format!(
            "<script>(() => {{ \
            const reload = () => fetch(location.href).then(() => location.reload(), () => setTimeout(reload, 300)); \
            const connect = () => {{ \
            const socket = new WebSocket('ws://127.0.0.1:{port}'); \
            socket.addEventListener('message', (e) => {{ if (e.data !== '{build}') reload(); }}); \
            socket.addEventListener('close', () => setTimeout(connect, 1000)); \
            }}; connect(); }})();</script>"
        )
    }
}

#[derive(Default)]
struct Latest {
    build: Mutex<Option<u64>>,
    changed: Condvar,
}

/// Tells every connected page which build is the latest
pub struct ReloadServer {
    latest: Arc<Latest>,
    port: u16,
}

impl ReloadServer {
    pub fn start() -> Result<Self> {
        Self::start_on(PREFERRED_PORT)
    }

    fn start_on(preferred_port: u16) -> Result<Self> {
        let addrs = [preferred_port, 0].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
        let listener = TcpListener::bind(&addrs[..])?;
        let port = listener.local_addr()?.port();
        let latest = Arc::new(Latest::default());

        let shared = latest.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let latest = shared.clone();
                thread::spawn(move || {
                    let Ok(mut ws) = accept(stream) else { return };
                    let mut sent = None;
                    loop {
                        let build = *latest
                            .changed
                            .wait_while(latest.build.lock().unwrap(), |build| *build == sent)
                            .unwrap();
                        let Some(id) = build else { return };
                        if ws.send(Message::Text(id.to_string().into())).is_err() {
                            return;
                        }
                        sent = build;
                    }
                });
            }
        });

        Ok(Self { latest, port })
    }

    /// Ids are timestamps, so they also differ between runs of the server
    pub fn next_build(&self) -> PageReload {
        let build = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        PageReload {
            build,
            port: self.port,
        }
    }

    pub fn publish(&self, page_reload: PageReload) {
        *self.latest.build.lock().unwrap() = Some(page_reload.build);
        self.latest.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::{connect, stream::MaybeTlsStream, WebSocket};

    type Client = WebSocket<MaybeTlsStream<std::net::TcpStream>>;

    fn client(port: u16) -> Client {
        connect(format!("ws://127.0.0.1:{port}")).unwrap().0
    }

    fn read(client: &mut Client) -> String {
        client.read().unwrap().to_text().unwrap().to_string()
    }

    #[test]
    fn every_client_hears_about_every_build() {
        let server = ReloadServer::start_on(0).unwrap();
        let publish = |build| {
            server.publish(PageReload {
                build,
                port: server.port,
            })
        };

        publish(1);
        let mut a = client(server.port);
        let mut b = client(server.port);
        drop(client(server.port));
        assert_eq!(("1", "1"), (&*read(&mut a), &*read(&mut b)));

        for build in 2..5 {
            publish(build);
            assert_eq!(build.to_string(), read(&mut a));
            assert_eq!(build.to_string(), read(&mut b));
        }

        assert_eq!("4", read(&mut client(server.port)));
    }

    #[test]
    fn falls_back_to_a_free_port() {
        let first = ReloadServer::start_on(0).unwrap();
        let second = ReloadServer::start_on(first.port).unwrap();
        assert_ne!(first.port, second.port);
    }
}
