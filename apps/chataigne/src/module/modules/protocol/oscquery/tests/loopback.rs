use crate::app::{AppEngine, AppNode, ModuleManager, OscQueryModule};
use futures_util::{SinkExt, StreamExt};
use golden_core::{
    app::{from_sparse_project_json, prepare_engine_for_runtime, to_sparse_project_json_pretty},
    edit::Edit,
    node::{Folder, Node, NodeId},
    parameter::{ParamValue, ParameterEventBehaviour},
    process_ctx::ExecutionPhase,
};
use rosc::{decoder, encoder, OscMessage, OscPacket, OscType};
use serde_json::{json, Value};
use std::{
    io::Read,
    net::{TcpListener, UdpSocket},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc as async_mpsc, oneshot},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

struct Peer {
    http_port: u16,
    ws_port: u16,
    osc: UdpSocket,
    remote: Arc<Mutex<Value>>,
    websocket: async_mpsc::UnboundedSender<Message>,
    controls: mpsc::Receiver<(usize, Value)>,
    stop: Option<oneshot::Sender<()>>,
}

impl Peer {
    fn new() -> Self {
        Self::with_advertised_ports(true)
    }

    fn with_advertised_ports(advertise: bool) -> Self {
        let http = TcpListener::bind("127.0.0.1:0").unwrap();
        let ws = TcpListener::bind("127.0.0.1:0").unwrap();
        let osc = UdpSocket::bind("127.0.0.1:0").unwrap();
        http.set_nonblocking(true).unwrap();
        ws.set_nonblocking(true).unwrap();
        osc.set_nonblocking(true).unwrap();
        let http_port = http.local_addr().unwrap().port();
        let ws_port = ws.local_addr().unwrap().port();
        let osc_port = osc.local_addr().unwrap().port();
        let remote = Arc::new(Mutex::new(json!({
            "FULL_PATH": "/", "CONTENTS": {
                "mixer": { "FULL_PATH": "/mixer", "CONTENTS": {
                    "gain": { "FULL_PATH": "/mixer/gain", "TYPE": "f", "ACCESS": 3, "VALUE": [0.25] }
                }},
                "meter": { "FULL_PATH": "/meter", "TYPE": "i", "ACCESS": 1, "VALUE": [4] }
            }
        })));
        let namespace = Arc::clone(&remote);
        let (websocket, outgoing) = async_mpsc::unbounded_channel();
        let (received, controls) = mpsc::channel();
        let (stop, closed) = oneshot::channel();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let info = if advertise {
                    json!({
                        "OSC_PORT": osc_port, "OSC_TRANSPORT": "UDP", "WS_PORT": ws_port,
                        "EXTENSIONS": { "LISTEN": true, "VALUE": true, "PATH_ADDED": true }
                    })
                } else {
                    json!({
                        "OSC_PORT": osc_port, "OSC_TRANSPORT": "UDP", "WS_PORT": http_port,
                        "EXTENSIONS": { "VALUE": true }
                    })
                };
                let http = tokio::net::TcpListener::from_std(http).unwrap();
                let ws = tokio::net::TcpListener::from_std(ws).unwrap();
                tokio::select! {
                    () = serve_http(http, info, namespace) => {}
                    () = serve_websocket(ws, outgoing, received) => {}
                    _ = closed => {}
                }
            });
        });
        Self {
            http_port,
            ws_port,
            osc,
            remote,
            websocket,
            controls,
            stop: Some(stop),
        }
    }

    fn value(&self, address: &str, value: OscType) {
        let packet = encoder::encode(&OscPacket::Message(OscMessage {
            addr: address.into(),
            args: vec![value],
        }))
        .unwrap();
        self.websocket.send(Message::Binary(packet.into())).unwrap();
    }

    fn next_packet(&self) -> Option<OscMessage> {
        let mut bytes = [0; 4096];
        match self.osc.recv(&mut bytes) {
            Ok(length) => {
                let (_, OscPacket::Message(message)) = decoder::decode_udp(&bytes[..length]).unwrap() else {
                    panic!("expected OSC message");
                };
                Some(message)
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
            Err(error) => panic!("OSC receive failed: {error}"),
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

async fn serve_http(listener: tokio::net::TcpListener, info: Value, remote: Arc<Mutex<Value>>) {
    while let Ok((mut socket, _)) = listener.accept().await {
        let mut request = Vec::new();
        loop {
            let mut chunk = [0; 512];
            let len = socket.read(&mut chunk).await.unwrap();
            if len == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..len]);
            if request.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let body = if request.starts_with(b"GET /?HOST_INFO ") {
            info.to_string()
        } else {
            remote.lock().unwrap().to_string()
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
    }
}

async fn serve_websocket(
    listener: tokio::net::TcpListener,
    mut outgoing: async_mpsc::UnboundedReceiver<Message>,
    observed: mpsc::Sender<(usize, Value)>,
) {
    let mut epoch = 0;
    while let Ok((socket, _)) = listener.accept().await {
        let mut ws = accept_async(socket).await.unwrap();
        epoch += 1;
        loop {
            tokio::select! {
                frame = ws.next() => match frame {
                    Some(Ok(Message::Text(text))) => observed.send((epoch, serde_json::from_str(&text).unwrap())).unwrap(),
                    Some(Ok(Message::Ping(_))) => { let _ = ws.flush().await; }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    _ => {}
                },
                frame = outgoing.recv() => {
                    let Some(frame) = frame else { return };
                    let close = frame.is_close();
                    if ws.send(frame).await.is_err() || close { break; }
                }
            }
        }
    }
}

fn until<T>(engine: &mut AppEngine, detail: &str, mut check: impl FnMut(&AppEngine) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        engine.apply_edits().expect("apply pending edits");
        engine
            .dispatch_inbox(ExecutionPhase::EngineTick)
            .expect("dispatch pending events");
        engine.run_tick(Duration::from_millis(5)).expect("service module");
        engine.apply_edits().expect("apply worker edits");
        if let Some(value) = check(engine) {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {detail}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn path(engine: &AppEngine, start: NodeId, path: &str) -> Option<NodeId> {
    let snapshot = engine.process_tree_snapshot();
    path.split('/').try_fold(start, |parent, key| {
        snapshot
            .find_child_by_decl_id(parent, key)
            .or_else(|| snapshot.find_child(parent, key))
    })
}

fn value(engine: &AppEngine, id: NodeId) -> Option<ParamValue> {
    engine
        .nodes
        .get(id)?
        .engine_param_snapshot()
        .map(|parameter| parameter.value)
}

fn set(engine: &mut AppEngine, node: NodeId, value: ParamValue) {
    engine.edits.push(Edit::SetParam {
        node,
        value,
        behaviour: ParameterEventBehaviour::Append,
    });
}

fn expect_control(engine: &mut AppEngine, peer: &Peer, epoch: usize, command: &str, address: &str) {
    until(engine, &format!("{command} {address} on connection {epoch}"), |_| {
        peer.controls.try_iter().find(|(actual_epoch, frame)| {
            *actual_epoch == epoch && frame["COMMAND"] == command && frame["DATA"] == address
        })
    });
}

fn module() -> (AppEngine, NodeId) {
    let mut engine = AppEngine::new(Folder::new("root").into());
    engine.add_node(ModuleManager::new().into(), None);
    engine.apply_edits().unwrap();
    let manager = engine.nodes.get(engine.root).unwrap().node_data().first_child.unwrap();
    engine.add_user_item(OscQueryModule::create().into(), Some(manager));
    engine.apply_edits().unwrap();
    let module = engine.nodes.get(manager).unwrap().node_data().first_child.unwrap();
    until(&mut engine, "module settings", |engine| {
        path(engine, module, "connection/source")
    });
    (engine, module)
}

fn configure_manual(engine: &mut AppEngine, module: NodeId, peer: &Peer) {
    let source = path(engine, module, "connection/source").unwrap();
    let port = path(engine, module, "connection/query_port").unwrap();
    set(engine, source, ParamValue::Enum("manual".into()));
    set(engine, port, ParamValue::Int(i32::from(peer.http_port)));
}

#[test]
fn oscquery_mirror_subscriptions_exclusions_and_connection_sync() {
    let peer = Peer::new();
    peer.remote.lock().unwrap()["FULL_PATH"] = json!("/Fixture");
    assert_ne!(peer.http_port, peer.ws_port);
    let (mut engine, module) = module();
    let node = engine.nodes.get(module).unwrap();
    assert_eq!(
        node.engine_script_descriptor().methods,
        ["refresh", "setListening", "setBranchSynced"]
    );
    let tester = path(&engine, module, "command_tester").unwrap();
    assert!(engine
        .nodes
        .get(tester)
        .unwrap()
        .user_creatable_items()
        .iter()
        .any(|item| item.node_type == "oscquery_refresh_command"));
    configure_manual(&mut engine, module, &peer);
    let connected = path(&engine, module, "connection/connected").unwrap();
    let direction = path(&engine, module, "parameters/sync_direction").unwrap();
    let gain_path = "values/remote/mixer/gain";
    let gain = until(&mut engine, "remote mirror", |engine| {
        (value(engine, connected) == Some(ParamValue::Bool(true)))
            .then(|| path(engine, module, &format!("{gain_path}/value")))
            .flatten()
    });
    assert_eq!(value(&engine, gain), Some(ParamValue::Float(0.25)));
    let gain_uuid = engine.nodes.get(gain).unwrap().node_data().meta.uuid;
    let mixer_listen = path(&engine, module, "values/remote/mixer/listen").unwrap();
    let gain_listen = path(&engine, module, &format!("{gain_path}/listen")).unwrap();
    set(&mut engine, mixer_listen, ParamValue::Enum("on".into()));
    expect_control(&mut engine, &peer, 1, "LISTEN", "/mixer/gain");
    peer.value("/mixer/gain", OscType::Float(0.5));
    until(&mut engine, "incoming feedback", |engine| {
        (value(engine, gain) == Some(ParamValue::Float(0.5))).then_some(())
    });
    assert!(peer.next_packet().is_none(), "remote feedback must not echo");
    set(&mut engine, gain_listen, ParamValue::Enum("off".into()));
    expect_control(&mut engine, &peer, 1, "IGNORE", "/mixer/gain");
    assert!(
        peer.next_packet().is_none(),
        "remote feedback must not echo after callbacks dispatch"
    );
    set(&mut engine, gain_listen, ParamValue::Enum("on".into()));
    expect_control(&mut engine, &peer, 1, "LISTEN", "/mixer/gain");
    set(&mut engine, gain, ParamValue::Float(0.75));
    let packet = until(&mut engine, "OSC on advertised UDP port", |_| peer.next_packet());
    assert_eq!(packet.addr, "/mixer/gain");
    assert_eq!(packet.args, vec![OscType::Float(0.75)]);

    set(&mut engine, direction, ParamValue::Enum("local".into()));
    until(&mut engine, "sync preference applied", |engine| {
        (value(engine, direction) == Some(ParamValue::Enum("local".into()))).then_some(())
    });
    peer.websocket.send(Message::Close(None)).unwrap();
    expect_control(&mut engine, &peer, 2, "LISTEN", "/mixer/gain");
    let packet = until(&mut engine, "push local value on reconnect", |_| peer.next_packet());
    assert_eq!(packet.args, vec![OscType::Float(0.75)]);
    assert_eq!(engine.nodes.get(gain).unwrap().node_data().meta.uuid, gain_uuid);

    peer.remote.lock().unwrap()["CONTENTS"]["mixer"]["CONTENTS"]["muted"] = json!({
        "FULL_PATH": "/mixer/muted", "TYPE": "F", "ACCESS": 3, "VALUE": [false]
    });
    peer.websocket
        .send(Message::Text(
            json!({ "COMMAND": "PATH_ADDED", "DATA": "/mixer/muted" })
                .to_string()
                .into(),
        ))
        .unwrap();
    expect_control(&mut engine, &peer, 2, "LISTEN", "/mixer/muted");
    assert_eq!(engine.nodes.get(gain).unwrap().node_data().meta.uuid, gain_uuid);
    let exclude = path(&engine, module, "values/remote/mixer/excludeBranch").unwrap();
    set(&mut engine, exclude, ParamValue::Trigger());
    expect_control(&mut engine, &peer, 2, "IGNORE", "/mixer/gain");
    assert!(path(&engine, module, gain_path).is_none());
    let saved = to_sparse_project_json_pretty(&engine).unwrap();
    let mut loaded = from_sparse_project_json::<AppNode>(&saved).unwrap();
    let loaded_manager = loaded.nodes.get(loaded.root).unwrap().node_data().first_child.unwrap();
    let loaded_module = loaded
        .nodes
        .get(loaded_manager)
        .unwrap()
        .node_data()
        .first_child
        .unwrap();
    let exclusions = path(&loaded, loaded_module, "parameters/excluded_branches").unwrap();
    let entry = loaded.nodes.get(exclusions).unwrap().node_data().first_child.unwrap();
    let restore = path(&loaded, entry, "syncBranch").unwrap();
    assert!(path(&loaded, loaded_module, gain_path).is_none());
    drop(engine);
    prepare_engine_for_runtime(&mut loaded).unwrap();
    set(&mut loaded, restore, ParamValue::Trigger());
    until(&mut loaded, "restored branch", |engine| {
        path(engine, loaded_module, gain_path)
    });
}

#[test]
fn oscquery_manual_ports_override_advertisements_and_write_framed_tcp() {
    let peer = Peer::with_advertised_ports(false);
    let osc = TcpListener::bind("127.0.0.1:0").unwrap();
    osc.set_nonblocking(true).unwrap();
    let (mut engine, module) = module();
    configure_manual(&mut engine, module, &peer);
    let ws_port = path(&engine, module, "connection/websocket_port").unwrap();
    let osc_port = path(&engine, module, "connection/osc_port").unwrap();
    let protocol = path(&engine, module, "connection/osc_transport").unwrap();
    let listen = path(&engine, module, "parameters/listen_by_default").unwrap();
    let connected = path(&engine, module, "connection/connected").unwrap();
    set(&mut engine, ws_port, ParamValue::Int(i32::from(peer.ws_port)));
    set(
        &mut engine,
        osc_port,
        ParamValue::Int(i32::from(osc.local_addr().unwrap().port())),
    );
    set(&mut engine, protocol, ParamValue::Enum("tcp".into()));
    set(&mut engine, listen, ParamValue::Bool(true));
    let mut socket = until(&mut engine, "OSC TCP connection", |_| {
        osc.accept().ok().map(|(socket, _)| socket)
    });
    expect_control(&mut engine, &peer, 1, "LISTEN", "/mixer/gain");
    let gain = until(&mut engine, "TCP module ready", |engine| {
        (value(engine, connected) == Some(ParamValue::Bool(true)))
            .then(|| path(engine, module, "values/remote/mixer/gain/value"))
            .flatten()
    });
    set(&mut engine, gain, ParamValue::Float(0.625));
    until(&mut engine, "dispatch local edit", |engine| {
        (value(engine, gain) == Some(ParamValue::Float(0.625))).then_some(())
    });
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let mut size = [0; 4];
    socket.read_exact(&mut size).unwrap();
    let mut packet = vec![0; u32::from_be_bytes(size) as usize];
    socket.read_exact(&mut packet).unwrap();
    assert_eq!(
        decoder::decode_udp(&packet).unwrap().1,
        OscPacket::Message(OscMessage {
            addr: "/mixer/gain".into(),
            args: vec![OscType::Float(0.625)]
        })
    );
    assert!(peer.next_packet().is_none());
}

#[test]
#[ignore = "requires multicast support on the local interface"]
fn oscquery_discovers_and_connects_to_an_advertised_server() {
    let peer = Peer::new();
    let publisher = mdns_sd::ServiceDaemon::new().unwrap();
    let instance = format!("Chataigne OSCQuery Fixture {}", std::process::id());
    let info = mdns_sd::ServiceInfo::new(
        "_oscjson._tcp.local.",
        &instance,
        "chataigne-oscquery-fixture.local.",
        "127.0.0.1",
        peer.http_port,
        None,
    )
    .unwrap();
    let name = info.get_fullname().to_owned();
    publisher.register(info).unwrap();
    let (mut engine, module) = module();
    let selector = path(&engine, module, "connection/discovered_server").unwrap();
    let connected = path(&engine, module, "connection/connected").unwrap();
    until(&mut engine, "advertisement in the server selector", |engine| {
        let snapshot = engine.process_tree_snapshot();
        let options = &snapshot.node(selector)?.param_constraints.as_ref()?.enum_options;
        options.contains_variant(&name).then_some(())
    });
    set(&mut engine, selector, ParamValue::Enum(name.clone()));
    until(&mut engine, "discovered server connection", |engine| {
        (value(engine, connected) == Some(ParamValue::Bool(true))).then_some(())
    });
    publisher.unregister(&name).unwrap();
    until(&mut engine, "discovered server retirement", |engine| {
        (value(engine, connected) == Some(ParamValue::Bool(false))).then_some(())
    });
    publisher.shutdown().unwrap();
}
