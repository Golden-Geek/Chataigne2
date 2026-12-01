use mdns_sd::{Receiver, ServiceDaemon, ServiceEvent};
use std::{collections::BTreeMap, net::IpAddr};

const SERVICE: &str = "_oscjson._tcp.local.";
const MAX_SERVICES: usize = 256;

pub(super) struct Discovery {
    daemon: ServiceDaemon,
    receiver: Receiver<ServiceEvent>,
    catalog: BTreeMap<String, (IpAddr, u16)>,
}

impl Discovery {
    pub fn browse() -> Result<Self, String> {
        let daemon = ServiceDaemon::new().map_err(|error| error.to_string())?;
        let receiver = match daemon.browse(SERVICE) {
            Ok(receiver) => receiver,
            Err(error) => {
                let _ = daemon.shutdown();
                return Err(error.to_string());
            }
        };
        Ok(Self {
            daemon,
            receiver,
            catalog: BTreeMap::new(),
        })
    }

    pub async fn update(&mut self) -> Option<Vec<String>> {
        loop {
            let event = self.receiver.recv_async().await.ok()?;
            let changed = match event {
                ServiceEvent::ServiceResolved(service) => {
                    let name = service.get_fullname().to_owned();
                    let port = service.get_port();
                    let addresses = service.get_addresses();
                    let address = addresses
                        .iter()
                        .filter_map(|scoped| {
                            let address = scoped.to_ip_addr();
                            // Link-local IPv6 needs an interface scope that HTTP URLs cannot retain.
                            match address {
                                IpAddr::V6(address) if address.is_unicast_link_local() => None,
                                address => Some(address),
                            }
                        })
                        .min_by_key(|address| (address.is_ipv6(), *address));
                    if port == 0 || (self.catalog.len() == MAX_SERVICES && !self.catalog.contains_key(&name)) {
                        false
                    } else if let Some(address) = address {
                        self.catalog.insert(name, (address, port)) != Some((address, port))
                    } else {
                        self.catalog.remove(&name).is_some()
                    }
                }
                ServiceEvent::ServiceRemoved(_, name) => self.catalog.remove(&name).is_some(),
                _ => false,
            };
            if changed {
                return Some(self.catalog.keys().cloned().collect());
            }
        }
    }

    pub fn endpoint(&self, name: &str) -> Option<(IpAddr, u16)> {
        self.catalog.get(name).copied()
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}
