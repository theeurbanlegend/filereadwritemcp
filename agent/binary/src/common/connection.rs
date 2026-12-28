use crate::common::launcher::{self, Event};
use futures_util::FutureExt;
use rust_socketio::asynchronous::{Client, ClientBuilder};
use std::net::{IpAddr, UdpSocket};
use std::time::{Duration, Instant, SystemTime};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};

const NETWORK_POLL: Duration = Duration::from_secs(2);
const SLEEP_GAP: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const STABLE_UPTIME: Duration = Duration::from_secs(60);
const NETWORK_SETTLE: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_secs(300);
const BACKOFF_SECS: [u64; 5] = [1, 2, 5, 10, 30];

/// Tells the supervisor that the current connection is finished, and why.
#[derive(Clone)]
pub struct Lost(mpsc::UnboundedSender<String>);

impl Lost {
    pub fn report(&self, reason: impl Into<String>) {
        let _ = self.0.send(reason.into());
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Network {
    ip: Option<IpAddr>,
    wakes: u64,
}

/// The local address the OS would use to reach the internet, or None without a route.
/// Connecting a UDP socket only does a route lookup; nothing is sent.
fn outbound_ip() -> Option<IpAddr> {
    [
        ("0.0.0.0:0", "1.1.1.1:80"),
        ("[::]:0", "[2606:4700:4700::1111]:80"),
    ]
    .into_iter()
    .find_map(|(bind, target)| {
        let socket = UdpSocket::bind(bind).ok()?;
        socket.connect(target).ok()?;
        socket.local_addr().ok().map(|addr| addr.ip())
    })
}

/// Changes whenever the route out changes or the machine wakes from sleep.
pub fn watch_network() -> watch::Receiver<Network> {
    let mut network = Network {
        ip: outbound_ip(),
        wakes: 0,
    };
    let (sender, receiver) = watch::channel(network);
    tokio::spawn(async move {
        let mut last_tick = SystemTime::now();
        while !sender.is_closed() {
            tokio::time::sleep(NETWORK_POLL).await;
            let now = SystemTime::now();
            if now.duration_since(last_tick).unwrap_or_default() > SLEEP_GAP {
                network.wakes += 1;
            }
            last_tick = now;
            network.ip = outbound_ip();
            sender.send_if_modified(|current| {
                let changed = *current != network;
                *current = network;
                changed
            });
        }
    });
    receiver
}

fn backoff(attempt: usize) -> Duration {
    Duration::from_secs(BACKOFF_SECS[attempt.min(BACKOFF_SECS.len() - 1)])
}

/// Keeps one connection to the router alive, building a fresh client after every loss.
/// `on_tick` runs every five minutes while connected.
///
/// rust_socketio's own reconnect loop is not used: it has no connect timeout, and it stops
/// waiting between attempts after 15 minutes offline.
pub async fn keep_connected(
    mut network: watch::Receiver<Network>,
    build: impl Fn(Lost) -> ClientBuilder,
    on_tick: impl AsyncFn(&Client),
) {
    let mut attempt = 0;
    loop {
        network.borrow_and_update();
        let started = Instant::now();
        // The clone leaves a change seen in there unseen here, so the wait below ends at once.
        let reason = run_connection(network.clone(), &build, &on_tick).await;
        if started.elapsed() >= STABLE_UPTIME {
            attempt = 0;
        }
        let delay = backoff(attempt);
        attempt += 1;
        log::warn!(
            "Not connected to router: {reason}. Retrying in {}s",
            delay.as_secs()
        );
        launcher::emit(Event::Disconnected { reason });
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            Ok(()) = network.changed() => {
                log::info!("Network changed; reconnecting now");
                attempt = 0;
                tokio::time::sleep(NETWORK_SETTLE).await;
            }
        }
    }
}

/// Shuts down without waiting, including when the future holding it is dropped on exit.
/// Dropping a bare `Runtime` inside async code panics.
struct ConnectionRuntime(Option<Runtime>);

impl Drop for ConnectionRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// Runs a single connection until it is lost and returns the reason.
///
/// The client gets its own runtime because rust_socketio never exposes the task that drives
/// the socket. Shutting the runtime down is the only way to be sure a stuck one is gone.
async fn run_connection(
    mut network: watch::Receiver<Network>,
    build: &impl Fn(Lost) -> ClientBuilder,
    on_tick: &impl AsyncFn(&Client),
) -> String {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("router-connection")
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => return format!("could not start the connection: {e}"),
    };
    let (sender, mut lost) = mpsc::unbounded_channel();
    let on_end = Lost(sender.clone());
    // Called whenever the stream ends, even without a close or error event. Never returning
    // parks the library's reconnect loop until the runtime is shut down.
    let builder = build(Lost(sender)).on_reconnect(move || {
        on_end.report("connection closed");
        std::future::pending().boxed()
    });

    let connecting = runtime.spawn(builder.connect());
    let _runtime = ConnectionRuntime(Some(runtime));
    let session = async {
        let client = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(Ok(Ok(client))) => client,
            Ok(Ok(Err(e))) => return e.to_string(),
            Ok(Err(e)) => return format!("connection task failed: {e}"),
            Err(_) => return "connecting timed out".to_string(),
        };
        loop {
            tokio::select! {
                reason = lost.recv() => {
                    return reason.unwrap_or_else(|| "connection closed".to_string());
                }
                _ = tokio::time::sleep(TICK) => on_tick(&client).await,
            }
        }
    };
    tokio::select! {
        reason = session => reason,
        Ok(()) = network.changed() => "the network changed".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn offline() -> Network {
        Network { ip: None, wakes: 0 }
    }

    fn client_for(port: u16) -> ClientBuilder {
        ClientBuilder::new(format!("http://127.0.0.1:{port}"))
            .transport_type(rust_socketio::TransportType::Websocket)
    }

    fn silent_server() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    #[test]
    fn backoff_grows_and_then_holds() {
        let secs: Vec<u64> = (0..7).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 5, 10, 30, 30, 30]);
        assert_eq!(backoff(usize::MAX).as_secs(), 30);
    }

    #[tokio::test]
    async fn an_unreachable_router_is_a_reason_and_not_a_panic() {
        let (listener, port) = silent_server();
        drop(listener);
        let (_sender, network) = watch::channel(offline());
        let reason = run_connection(network, &|_| client_for(port), &async |_: &Client| {}).await;
        assert!(!reason.is_empty());
    }

    #[tokio::test]
    async fn a_network_change_abandons_a_stalled_connection() {
        let (_listener, port) = silent_server();
        let (sender, network) = watch::channel(offline());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            sender.send_modify(|n| n.wakes += 1);
            std::future::pending::<()>().await;
        });
        let started = Instant::now();
        let reason = run_connection(network, &|_| client_for(port), &async |_: &Client| {}).await;
        assert_eq!(reason, "the network changed");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn stopping_while_connecting_does_not_panic() {
        let (_listener, port) = silent_server();
        let (_sender, network) = watch::channel(offline());
        let build = |_| client_for(port);
        let on_tick = async |_: &Client| {};
        let connection = run_connection(network, &build, &on_tick);
        let stopped = tokio::time::timeout(Duration::from_millis(200), connection).await;
        assert!(stopped.is_err());
    }

    #[tokio::test]
    async fn a_network_change_cuts_the_backoff_short() {
        let (listener, port) = silent_server();
        drop(listener);
        let (sender, network) = watch::channel(offline());
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let task = tokio::spawn(async move {
            let build = move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                client_for(port)
            };
            keep_connected(network, build, async |_: &Client| {}).await;
        });
        // Attempts at about 0s, 1s, 3s and 8s; the next would be at 18s.
        tokio::time::sleep(Duration::from_millis(8_500)).await;
        let before = attempts.load(Ordering::SeqCst);
        sender.send_modify(|n| n.wakes += 1);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(before, 4);
        assert_eq!(attempts.load(Ordering::SeqCst), 5);
        task.abort();
    }
}
