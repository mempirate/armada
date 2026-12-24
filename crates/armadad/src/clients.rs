//! Connected clients: one JSON line per request or event, read and written on threads of
//! their own so a slow client never blocks the daemon.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, sync_channel};

use armada_proto::{ArtifactSnapshot, ClientRequest, ServerEvent};
use nanocode_sync::mpsc::UnboundedSender;

use crate::Inbox;

pub(crate) type ClientId = u64;

/// Lines a client may have queued before it counts as stalled and is disconnected.
const CLIENT_QUEUE: usize = 4096;

pub(crate) struct Client {
    tx: SyncSender<Arc<str>>,
    socket: TcpStream,
    /// Artifacts this client currently has open (for targeted `ArtifactUpdated` delivery).
    open_artifacts: HashSet<String>,
}

impl Drop for Client {
    /// Unblocks the client's writer (e.g. stuck on a stalled peer) and reader threads.
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

#[derive(Default)]
pub(crate) struct Clients(HashMap<ClientId, Client>);

impl Clients {
    pub(crate) fn insert(&mut self, id: ClientId, client: Client) {
        self.0.insert(id, client);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn remove(&mut self, id: ClientId) {
        self.0.remove(&id);
    }

    /// Serializes once and shares the line; a client whose queue is full or closed is dropped.
    pub(crate) fn broadcast(&mut self, event: &ServerEvent) {
        if self.0.is_empty() {
            return;
        }
        let Some(line) = encode(event) else {
            return;
        };
        self.0
            .retain(|_, client| client.tx.try_send(Arc::clone(&line)).is_ok());
    }

    pub(crate) fn send(&mut self, client: ClientId, event: &ServerEvent) {
        let Some(entry) = self.0.get(&client) else {
            return;
        };
        if encode(event).is_some_and(|line| entry.tx.try_send(line).is_err()) {
            self.0.remove(&client);
        }
    }

    pub(crate) fn subscribe_artifact(&mut self, client: ClientId, artifact_id: String) {
        if let Some(entry) = self.0.get_mut(&client) {
            entry.open_artifacts.insert(artifact_id);
        }
    }

    pub(crate) fn unsubscribe_artifact(&mut self, client: ClientId, artifact_id: &str) {
        if let Some(entry) = self.0.get_mut(&client) {
            entry.open_artifacts.remove(artifact_id);
        }
    }

    /// Serializes `ArtifactUpdated` once and sends it only to clients subscribed to that artifact.
    pub(crate) fn send_artifact_update(&mut self, artifact: &ArtifactSnapshot) {
        let id = &artifact.summary.id;
        if !self.0.values().any(|c| c.open_artifacts.contains(id)) {
            return;
        }
        let Some(line) = encode(&ServerEvent::ArtifactUpdated {
            artifact: artifact.clone(),
        }) else {
            return;
        };
        self.0.retain(|_, client| {
            !client.open_artifacts.contains(id) || client.tx.try_send(Arc::clone(&line)).is_ok()
        });
    }
}

/// Connects a stand-in client `id`; the receiver gets the lines it's sent.
#[cfg(test)]
pub(crate) fn test_client(
    clients: &mut Clients,
    id: ClientId,
) -> std::sync::mpsc::Receiver<Arc<str>> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (tx, rx) = sync_channel(CLIENT_QUEUE);
    clients.insert(
        id,
        Client {
            tx,
            socket,
            open_artifacts: HashSet::new(),
        },
    );
    rx
}

fn encode(event: &ServerEvent) -> Option<Arc<str>> {
    let mut line = serde_json::to_string(event).ok()?;
    line.push('\n');
    Some(line.into())
}

pub(crate) fn spawn_client_io(stream: TcpStream, client: ClientId, inbox: UnboundedSender<Inbox>) {
    let _ = stream.set_nodelay(true);
    let (Ok(writer), Ok(socket)) = (stream.try_clone(), stream.try_clone()) else {
        return;
    };
    let (tx, rx) = sync_channel::<Arc<str>>(CLIENT_QUEUE);
    if inbox
        .send(Inbox::Connected(
            client,
            Client {
                tx,
                socket,
                open_artifacts: HashSet::new(),
            },
        ))
        .is_err()
    {
        return;
    }

    std::thread::spawn(move || {
        let mut out = BufWriter::new(writer);
        // Write everything already queued, then flush once.
        while let Ok(line) = rx.recv() {
            let written = std::iter::once(line)
                .chain(rx.try_iter())
                .all(|line| out.write_all(line.as_bytes()).is_ok());
            if !written || out.flush().is_err() {
                break;
            }
        }
        // Closing the socket lets the reader notice a write failure.
        let _ = out.get_ref().shutdown(Shutdown::Both);
    });

    std::thread::spawn(move || {
        for line in BufReader::new(&stream).lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<ClientRequest>(trimmed) {
                Ok(req) => {
                    if inbox.send(Inbox::Request(client, req)).is_err() {
                        break;
                    }
                }
                Err(err) => eprintln!("armadad: client {client} sent a bad request: {err}"),
            }
        }
        let _ = inbox.send(Inbox::Disconnected(client));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn stalled_client_is_dropped_on_broadcast() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (tx, rx) = sync_channel(1);
        let mut clients = Clients::default();
        clients.insert(
            1,
            Client {
                tx,
                socket,
                open_artifacts: HashSet::new(),
            },
        );
        let event = ServerEvent::Notice {
            thread_id: None,
            text: "hi".into(),
        };
        clients.broadcast(&event);
        assert_eq!(clients.0.len(), 1);
        clients.broadcast(&event);
        assert!(clients.0.is_empty(), "a full queue should drop the client");
        assert_eq!(
            rx.recv().unwrap().as_ref(),
            encode(&event).unwrap().as_ref()
        );
    }
}
