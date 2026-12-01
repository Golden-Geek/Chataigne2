use super::{
    discovery_update, message_weight, publish, query_url, update_catalog, url, Address, Command, Configuration,
    Context, Discovery, Incoming, Outgoing, MAX_NAMESPACE, MAX_PACKET, QUEUE_BYTES, WAIT,
};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Url};
use rosc::{decoder, encoder, OscPacket};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::{self, Future},
    num::NonZeroUsize,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpStream, UdpSocket},
    sync::Notify,
    time,
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

type WebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "UPPERCASE")]
struct HostInfo {
    extensions: BTreeMap<String, bool>,
    osc_ip: Option<String>,
    osc_port: Option<u16>,
    osc_transport: Option<String>,
    #[serde(rename = "WS_IP")]
    ws_ip: Option<String>,
    #[serde(rename = "WS_PORT")]
    ws_port: Option<u16>,
}

impl HostInfo {
    fn supports(&self, extension: &str) -> bool {
        self.extensions.get(extension) == Some(&true)
    }

    fn websocket(&self) -> bool {
        self.supports("LISTEN")
            || ["PATH_ADDED", "PATH_CHANGED", "PATH_REMOVED", "PATH_RENAMED"]
                .into_iter()
                .any(|extension| self.supports(extension))
    }
}

pub(super) struct Session {
    query: Url,
    info: HostInfo,
    websocket: Option<WebSocket>,
    output: Output,
    root: Option<Address>,
    listen: bool,
}

pub(super) async fn open(client: &Client, config: &Configuration, query: Url) -> Result<Session, String> {
    let mut info_url = query.clone();
    info_url.set_query(Some("HOST_INFO"));
    let response = client.get(info_url).send().await.map_err(|error| error.to_string())?;
    let info: HostInfo = if matches!(response.status().as_u16(), 204 | 400 | 404 | 501) {
        HostInfo::default()
    } else {
        serde_json::from_slice(&body(response, 128 * 1024).await?).map_err(|error| error.to_string())?
    };
    let query_host = query.host_str().ok_or("OSCQuery HTTP host is missing")?;
    let query_port = query.port_or_known_default().ok_or("OSCQuery HTTP port is missing")?;
    let explicit_ws = config.ws_port != 0 || !config.ws_host.trim().is_empty() || config.ws_path != "/";
    let listen = info.supports("LISTEN") || explicit_ws;
    let websocket = if info.websocket() || explicit_ws {
        let host = endpoint_host(&config.ws_host, info.ws_ip.as_deref(), query_host);
        let port = override_port(config.ws_port, info.ws_port, query_port);
        let address = url("ws", host, port, &config.ws_path)?;
        let websocket_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_PACKET))
            .max_frame_size(Some(MAX_PACKET));
        Some(
            with_timeout(connect_async_with_config(
                address.as_str(),
                Some(websocket_config),
                true,
            ))
            .await?
            .0,
        )
    } else {
        None
    };
    let osc_host = endpoint_host(&config.osc_host, info.osc_ip.as_deref(), query_host);
    let osc_port = override_port(config.osc_port, info.osc_port, query_port);
    let protocol = match config.osc_transport.as_str() {
        "auto" => info.osc_transport.as_deref().unwrap_or("UDP"),
        protocol => protocol,
    };
    let output = Output::connect(osc_host.trim_matches(['[', ']']), osc_port, protocol).await?;
    let root = read_namespace(client, &query, &info).await?;
    Ok(Session {
        query,
        info,
        websocket,
        output,
        root: Some(root),
        listen,
    })
}

fn endpoint_host<'a>(manual: &'a str, advertised: Option<&'a str>, fallback: &'a str) -> &'a str {
    if !manual.trim().is_empty() {
        return manual.trim();
    }
    advertised
        .filter(|host| !matches!(*host, "" | "0.0.0.0" | "::" | "[::]"))
        .unwrap_or(fallback)
}

fn override_port(manual: u16, advertised: Option<u16>, fallback: u16) -> u16 {
    if manual != 0 {
        manual
    } else {
        advertised.filter(|port| *port != 0).unwrap_or(fallback)
    }
}

async fn body(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut response = response.error_for_status().map_err(|error| error.to_string())?;
    if response.content_length().is_some_and(|size| size > limit as u64) {
        return Err("OSCQuery response exceeds its size limit".into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len() + chunk.len() > limit {
            return Err("OSCQuery response exceeds its size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_namespace(client: &Client, url: &Url, info: &HostInfo) -> Result<Address, String> {
    let response = client
        .get(url.clone())
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let root = Address::parse(&body(response, MAX_NAMESPACE).await?, info.supports("VALUE"))?;
    if root.weight() > QUEUE_BYTES {
        return Err("OSCQuery namespace exceeds the decoded size limit".into());
    }
    Ok(root)
}

async fn with_timeout<T, E: std::fmt::Display>(operation: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    time::timeout(WAIT, operation)
        .await
        .map_err(|_| "OSCQuery socket timed out".to_string())?
        .map_err(|error| error.to_string())
}

impl Session {
    pub async fn run(
        &mut self,
        ctx: &Context,
        wake: &Notify,
        client: &Client,
        config: &Configuration,
        discovery: &mut Option<Discovery>,
        session: u64,
    ) -> Result<(), String> {
        let mut current = Arc::new(self.root.take().expect("new session has a namespace"));
        publish(
            ctx,
            Incoming::Namespace {
                session,
                root: Arc::clone(&current),
            },
        );
        let mut subscriptions = BTreeSet::new();
        let mut initialized = false;
        let mut commands = Vec::new();
        let mut heartbeat = time::interval_at(time::Instant::now() + Duration::from_secs(5), Duration::from_secs(5));
        heartbeat.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut last_input = time::Instant::now();
        let mut remote_refresh = None;
        let mut force_refresh = false;
        let announce_namespace = ["PATH_ADDED", "PATH_CHANGED", "PATH_REMOVED", "PATH_RENAMED"]
            .into_iter()
            .any(|extension| self.info.supports(extension));
        loop {
            if ctx.cancellation().is_cancelled() {
                return Ok(());
            }
            ctx.drain_commands(&mut commands, NonZeroUsize::new(32).unwrap());
            let had_commands = !commands.is_empty();
            for command in commands.drain(..) {
                match command {
                    Command::Synchronize {
                        session: target,
                        subscriptions: next,
                        push,
                    } if target == session => {
                        for message in push {
                            if ctx.cancellation().is_cancelled() {
                                return Ok(());
                            }
                            self.output.send(message).await?;
                        }
                        if let Some(websocket) = self.websocket.as_mut().filter(|_| self.listen) {
                            for path in subscriptions.difference(&next) {
                                send_control(websocket, "IGNORE", path).await?;
                            }
                            for path in next.difference(&subscriptions) {
                                if ctx.cancellation().is_cancelled() {
                                    return Ok(());
                                }
                                send_control(websocket, "LISTEN", path).await?;
                            }
                        }
                        if initialized && !self.listen && subscriptions != next {
                            force_refresh = true;
                            remote_refresh = Some(time::Instant::now());
                        }
                        subscriptions = next;
                        if !initialized {
                            initialized = true;
                            publish(
                                ctx,
                                Incoming::Connected {
                                    session,
                                    listen: self.listen,
                                },
                            );
                        }
                    }
                    Command::Send {
                        session: target,
                        message,
                    } if target == session && initialized => {
                        self.output.send(message).await?;
                    }
                    Command::Refresh => {
                        force_refresh = true;
                        remote_refresh = Some(time::Instant::now());
                    }
                    _ => {}
                }
            }
            tokio::select! {
                () = refresh_due(remote_refresh) => {
                    let root = read_namespace(client, &self.query, &self.info).await?;
                    let changed = if self.listen || subscriptions.is_empty() {
                        !current.same_layout(&root)
                    } else {
                        *current != root
                    };
                    if force_refresh || changed {
                        current = Arc::new(root);
                        publish(ctx, Incoming::Namespace { session, root: Arc::clone(&current) });
                    }
                    remote_refresh = None;
                    force_refresh = false;
                }
                message = next_frame(&mut self.websocket) => {
                    last_input = time::Instant::now();
                    match message? {
                        Message::Binary(bytes) if initialized => {
                            let mut bytes = bytes.to_vec();
                            if normalize_packet(&mut bytes, 0) {
                                if let Ok(([], packet)) = decoder::decode_udp(&bytes) {
                                    packet_events(ctx, session, packet, &subscriptions);
                                }
                            }
                        }
                        Message::Text(text) => {
                            if let Ok(change) = serde_json::from_str::<Value>(&text) {
                                if matches!(
                                    change["COMMAND"].as_str(), Some("PATH_ADDED" | "PATH_CHANGED" | "PATH_REMOVED" | "PATH_RENAMED")
                                ) {
                                    remote_refresh.get_or_insert(time::Instant::now() + Duration::from_millis(100));
                                }
                            }
                        }
                        Message::Ping(_) => {
                            if let Some(websocket) = &mut self.websocket {
                                with_timeout(websocket.flush()).await?;
                            }
                        }
                        Message::Close(_) => return Err("OSCQuery WebSocket closed".into()),
                        _ => {}
                    }
                }
                names = discovery_update(discovery) => {
                    update_catalog(ctx, discovery, names);
                    if config.discover && query_url(config, discovery.as_ref())? != Some(self.query.clone()) {
                        return Ok(());
                    }
                }
                result = self.output.check_tcp() => result?,
                _ = heartbeat.tick() => {
                    if let Some(websocket) = &mut self.websocket {
                        if last_input.elapsed() >= Duration::from_secs(15) {
                            return Err("OSCQuery WebSocket heartbeat timed out".into());
                        }
                        with_timeout(websocket.send(Message::Ping(Vec::new().into()))).await?;
                    }
                    // This is also the liveness check for an HTTP-only server.
                    if self.websocket.is_none() || !announce_namespace {
                        remote_refresh.get_or_insert(time::Instant::now());
                    }
                }
                () = wake.notified() => {}
                () = async {}, if had_commands => {}
            }
        }
    }
}

async fn refresh_due(at: Option<time::Instant>) {
    match at {
        Some(at) => time::sleep_until(at).await,
        None => future::pending().await,
    }
}

async fn next_frame(websocket: &mut Option<WebSocket>) -> Result<Message, String> {
    match websocket {
        Some(websocket) => websocket
            .next()
            .await
            .ok_or("OSCQuery WebSocket closed")?
            .map_err(|error| error.to_string()),
        None => future::pending().await,
    }
}

async fn send_control(websocket: &mut WebSocket, command: &str, path: &str) -> Result<(), String> {
    with_timeout(websocket.send(Message::Text(
        json!({ "COMMAND": command, "DATA": path }).to_string().into(),
    )))
    .await
}

fn packet_events(ctx: &Context, session: u64, packet: OscPacket, subscriptions: &BTreeSet<String>) {
    match packet {
        OscPacket::Message(message) if subscriptions.contains(&message.addr) => {
            let weight = message_weight(&message);
            publish(
                ctx,
                Incoming::Packet {
                    session,
                    message,
                    weight,
                },
            );
        }
        OscPacket::Bundle(bundle) => {
            for packet in bundle.content {
                packet_events(ctx, session, packet, subscriptions);
            }
        }
        _ => {}
    }
}

fn normalize_packet(bytes: &mut [u8], depth: usize) -> bool {
    if depth > 24 {
        return false;
    }
    if bytes.starts_with(b"#bundle\0") {
        let Some(mut elements) = bytes.get_mut(16..) else {
            return false;
        };
        while !elements.is_empty() {
            let Some(length) = elements
                .get(..4)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_be_bytes)
            else {
                return false;
            };
            let Some((element, remaining)) = elements[4..].split_at_mut_checked(length as usize) else {
                return false;
            };
            if !normalize_packet(element, depth + 1) {
                return false;
            }
            elements = remaining;
        }
        return true;
    }
    let Some(address_end) = bytes.iter().position(|byte| *byte == 0) else {
        return false;
    };
    let Some(tags) = bytes.get_mut(((address_end + 4) & !3)..) else {
        return false;
    };
    let Some(end) = tags.iter().position(|byte| *byte == 0).filter(|end| *end <= 65) else {
        return false;
    };
    // OSC symbols and strings have the same binary representation. rosc only supplies strings.
    for tag in &mut tags[..end] {
        if *tag == b'S' {
            *tag = b's';
        }
    }
    true
}

enum Output {
    Udp(UdpSocket),
    Tcp(TcpStream),
}

impl Output {
    async fn connect(host: &str, port: u16, protocol: &str) -> Result<Self, String> {
        if protocol.eq_ignore_ascii_case("tcp") {
            let stream = with_timeout(TcpStream::connect((host, port))).await?;
            stream.set_nodelay(true).map_err(|error| error.to_string())?;
            return Ok(Self::Tcp(stream));
        }
        if !protocol.eq_ignore_ascii_case("udp") {
            return Err(format!("Unsupported OSCQuery OSC_TRANSPORT '{protocol}'"));
        }
        let addresses = with_timeout(tokio::net::lookup_host((host, port))).await?;
        for address in addresses {
            let bind = if address.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
            if let Ok(socket) = UdpSocket::bind(bind).await {
                if socket.connect(address).await.is_ok() {
                    return Ok(Self::Udp(socket));
                }
            }
        }
        Err("Could not open the OSC UDP endpoint".into())
    }

    async fn send(&mut self, outgoing: Outgoing) -> Result<(), String> {
        let address_padded = (outgoing.message.addr.len() + 4) & !3;
        let packet = OscPacket::Message(outgoing.message);
        match self {
            Self::Udp(socket) => {
                let mut bytes = encoder::encode(&packet).map_err(|error| error.to_string())?;
                restore_symbol_tags(&mut bytes[address_padded + 1..], outgoing.symbol_tags);
                with_timeout(socket.send(&bytes)).await?;
            }
            Self::Tcp(stream) => {
                let mut bytes = encoder::encode_tcp(&packet).map_err(|error| error.to_string())?;
                restore_symbol_tags(&mut bytes[address_padded + 5..], outgoing.symbol_tags);
                with_timeout(stream.write_all(&bytes)).await?;
            }
        }
        Ok(())
    }

    async fn check_tcp(&self) -> Result<(), String> {
        let Self::Tcp(stream) = self else {
            return future::pending().await;
        };
        loop {
            stream.readable().await.map_err(|error| error.to_string())?;
            match stream.try_read(&mut [0; 4096]) {
                Ok(0) => return Err("OSC TCP connection closed".into()),
                Ok(_) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
}

fn restore_symbol_tags(tags: &mut [u8], mut symbols: u64) {
    while symbols != 0 {
        let index = symbols.trailing_zeros() as usize;
        if let Some(tag) = tags.get_mut(index).filter(|tag| **tag == b's') {
            *tag = b'S';
        }
        symbols &= symbols - 1;
    }
}
