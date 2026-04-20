use crossbeam_channel::{unbounded, Sender};
use std::net::TcpListener;
use std::thread;
use tungstenite::{accept, Message};

pub fn init_websockets() -> (thread::JoinHandle<()>, Sender<()>) {
    let (tx, rx) = unbounded::<()>();

    let thread = thread::spawn(move || {
        let server = TcpListener::bind("127.0.0.1:2794").unwrap();

        for stream in server.incoming().flatten() {
            let rx = rx.clone();

            thread::spawn(move || {
                let mut ws = match accept(stream) {
                    Ok(ws) => ws,
                    Err(_) => return,
                };

                let _ = rx.recv();

                let _ = ws.send(Message::Text("reload".into()));
            });
        }
    });

    (thread, tx)
}
