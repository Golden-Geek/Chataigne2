mod session;

use super::{
    discovery::Discovery,
    namespace::{message_weight, Address, Outgoing},
};
use golden_io::{BoundedWorker, RetirementPool, WorkerContext, WorkerLimits, WorkerNotifier};
use reqwest::Url;
use rosc::OscMessage;
use std::{
    collections::BTreeSet,
    future,
    num::NonZeroUsize,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{sync::Notify, time};

const WAIT: Duration = Duration::from_secs(4);
const MAX_RETRY: Duration = Duration::from_secs(8);
const MAX_NAMESPACE: usize = 16 * 1024 * 1024;
const MAX_PACKET: usize = 1024 * 1024;
const QUEUE_BYTES: usize = 64 * 1024 * 1024;
type Context = WorkerContext<Command, Incoming>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Configuration {
    pub discover: bool,
    pub service: String,
    pub host: String,
    pub query_port: u16,
    pub ws_host: String,
    pub ws_port: u16,
    pub ws_path: String,
    pub osc_host: String,
    pub osc_port: u16,
    pub osc_transport: String,
}

#[derive(Debug)]
pub(super) enum Command {
    Synchronize {
        session: u64,
        subscriptions: BTreeSet<String>,
        push: Vec<Outgoing>,
    },
    Send {
        session: u64,
        message: Outgoing,
    },
    Refresh,
}

pub(super) enum Incoming {
    Catalog(Vec<String>),
    Namespace {
        session: u64,
        root: Arc<Address>,
    },
    Connected {
        session: u64,
        listen: bool,
    },
    Packet {
        session: u64,
        message: OscMessage,
        weight: usize,
    },
    Disconnected(String),
    Error(String),
}

pub(super) struct Transport {
    pub worker: BoundedWorker<Command, Incoming>,
    wake: Arc<Notify>,
}

impl Transport {
    pub fn start(config: Configuration, notifier: WorkerNotifier) -> Result<Self, String> {
        static POOL: OnceLock<RetirementPool> = OnceLock::new();
        let pool = POOL.get_or_init(|| RetirementPool::new(NonZeroUsize::new(32).unwrap()));
        let wake = Arc::new(Notify::new());
        let worker_wake = Arc::clone(&wake);
        let worker = BoundedWorker::spawn_notified(
            "oscquery-client",
            pool,
            WorkerLimits {
                command_items: 256,
                command_weight: QUEUE_BYTES,
                event_items: 512,
                event_weight: QUEUE_BYTES,
            },
            notifier,
            move |ctx| match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(run(&ctx, &worker_wake, &config)),
                Err(error) => publish(&ctx, Incoming::Error(error.to_string())),
            },
        )
        .map_err(|error| error.to_string())?;
        Ok(Self { worker, wake })
    }

    pub fn send(&self, command: Command, weight: usize) -> Result<(), String> {
        self.worker
            .send_weighted(command, weight)
            .map_err(|_| "OSCQuery command queue is full or closed")?;
        self.wake.notify_one();
        Ok(())
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.worker.cancel();
        self.wake.notify_one();
    }
}

fn publish(ctx: &Context, event: Incoming) {
    let weight = match &event {
        Incoming::Catalog(names) => 256 + names.iter().map(|name| 48 + name.capacity()).sum::<usize>(),
        Incoming::Namespace { root, .. } => root.weight(),
        Incoming::Packet { weight, .. } => *weight,
        Incoming::Connected { .. } => 32,
        Incoming::Disconnected(message) | Incoming::Error(message) => 64 + message.capacity(),
    };
    let _ = ctx.publish_weighted(event, weight);
}

async fn discovery_update(discovery: &mut Option<Discovery>) -> Option<Vec<String>> {
    match discovery {
        Some(discovery) => discovery.update().await,
        None => future::pending().await,
    }
}

async fn run(ctx: &Context, wake: &Notify, config: &Configuration) {
    let client = match reqwest::Client::builder()
        .timeout(WAIT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            publish(ctx, Incoming::Error(error.to_string()));
            return;
        }
    };
    let mut discovery = match Discovery::browse() {
        Ok(discovery) => Some(discovery),
        Err(error) => {
            if config.discover {
                publish(
                    ctx,
                    Incoming::Disconnected(format!("OSCQuery discovery failed: {error}")),
                );
            }
            None
        }
    };
    let mut epoch = 0;
    let mut retry = Duration::ZERO;
    let mut backoff = Duration::from_millis(250);
    loop {
        if ctx.cancellation().is_cancelled() {
            return;
        }
        if config.discover && discovery.is_none() {
            match Discovery::browse() {
                Ok(browser) => discovery = Some(browser),
                Err(_) => retry = MAX_RETRY,
            }
        }
        let endpoint = query_url(config, discovery.as_ref());
        let retry_discovery = config.discover && discovery.is_none();
        let attempt = async {
            time::sleep(retry).await;
            match &endpoint {
                Ok(Some(url)) => session::open(&client, config, url.clone()).await.map(Some),
                Ok(None) if retry_discovery => Ok(None),
                Ok(None) => future::pending().await,
                Err(error) => Err(error.clone()),
            }
        };
        let opened = tokio::select! {
            result = attempt => result,
            names = discovery_update(&mut discovery) => {
                update_catalog(ctx, &mut discovery, names);
                continue;
            }
            () = wake.notified() => {
                if ctx.cancellation().is_cancelled() { return; }
                let mut commands = Vec::new();
                ctx.drain_commands(&mut commands, NonZeroUsize::new(256).unwrap());
                if commands.iter().any(|command| matches!(command, Command::Refresh)) {
                    retry = Duration::ZERO;
                }
                continue;
            }
        };
        let result = match opened {
            Ok(Some(mut connection)) => {
                epoch += 1;
                let started = time::Instant::now();
                let result = connection.run(ctx, wake, &client, config, &mut discovery, epoch).await;
                if started.elapsed() > Duration::from_secs(5) {
                    backoff = Duration::from_millis(250);
                }
                result
            }
            Ok(None) => continue,
            Err(error) => Err(error),
        };
        if ctx.cancellation().is_cancelled() {
            return;
        }
        match result {
            Ok(()) => retry = Duration::ZERO,
            Err(error) => {
                publish(ctx, Incoming::Disconnected(error));
                retry = backoff;
                backoff = (backoff * 2).min(MAX_RETRY);
                continue;
            }
        }
        publish(ctx, Incoming::Disconnected(String::new()));
    }
}

fn update_catalog(ctx: &Context, discovery: &mut Option<Discovery>, names: Option<Vec<String>>) {
    if let Some(names) = names {
        publish(ctx, Incoming::Catalog(names));
    } else {
        *discovery = None;
        publish(ctx, Incoming::Catalog(Vec::new()));
    }
}

fn query_url(config: &Configuration, discovery: Option<&Discovery>) -> Result<Option<Url>, String> {
    if config.discover {
        return discovery
            .and_then(|discovery| discovery.endpoint(&config.service))
            .map(|(host, port)| url("http", &host.to_string(), port, "/"))
            .transpose();
    }
    url("http", &config.host, config.query_port, "/").map(Some)
}

fn url(scheme: &str, host: &str, port: u16, path: &str) -> Result<Url, String> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty()
        || host.len() > 253
        || host.contains(['/', '\\', '@', '#', '?', '%'])
        || port == 0
        || !path.starts_with('/')
        || path.len() > 2048
    {
        return Err("Invalid OSCQuery endpoint host, port or path".into());
    }
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let mut url = Url::parse(&format!("{scheme}://{host}:{port}/")).map_err(|error| error.to_string())?;
    url.set_path(path);
    Ok(url)
}
