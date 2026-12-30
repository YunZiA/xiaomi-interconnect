//! 同一条 P2P KCP 控制线路上的逻辑路由。连接 ID 用于协商，负载按本地地址查找。

use super::{
    handoff::{accepted_response, embedded_request},
    inbound::Upgrade,
    P2pSocket,
};
use crate::{
    channel_rpc::ChannelRpcServer,
    service_contract::{inline::InlineRouteContext, MediumKind},
    session::shared_routes::encode_quick_reciprocal_sync_info,
    wire::{
        kcp::XiaomiKcpSession,
        logical_channel::{
            decode_connected_payload, decode_connected_payload_v2, decode_connected_raw_payload_v2,
            decode_protocol_logical_frame, encode_connected_payload, encode_connected_payload_v2,
            encode_logical_transport_packet,
        },
        netbus_frame::{
            logi_conn_inner_frame::Frame, LogiConnFrame, LogiConnRequestFrame,
            TRANS_DATA_TYPE_LOGICAL_PAYLOAD, TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
            TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
        },
        trans_packet::encode_trans_packet,
    },
};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};

struct ActiveSocketGuard(Arc<AtomicUsize>);

impl Drop for ActiveSocketGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Channel {
    server: ChannelRpcServer,
    alive: Arc<AtomicBool>,
}

impl Drop for Channel {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

struct Route {
    local: u8,
    remote: u8,
    service: String,
    channel: Option<Channel>,
}

impl Route {
    fn send(
        &self,
        session: &mut XiaomiKcpSession,
        upgrade: &Upgrade,
        kind: u8,
        body: &[u8],
    ) -> anyhow::Result<()> {
        upgrade.client.stop.check()?;
        let encode = if kind == TRANS_DATA_TYPE_LOGICAL_PAYLOAD {
            encode_connected_payload
        } else {
            encode_connected_payload_v2
        };
        let connected = encode(self.remote, body, &upgrade.keys)?;
        session.send_message(&encode_trans_packet(kind, &connected)?)
    }

    fn open(
        &mut self,
        session: &mut XiaomiKcpSession,
        upgrade: &Upgrade,
        endpoint: SocketAddr,
        kind: u8,
        mut server: ChannelRpcServer,
        active_sockets: &Arc<AtomicUsize>,
    ) -> anyhow::Result<()> {
        if let Some(current) = self
            .channel
            .as_ref()
            .filter(|c| c.server.matches_socket_request(&server))
        {
            return self.send(session, upgrade, kind, &current.server.open_response()?);
        }
        self.send(session, upgrade, kind, &server.open_response()?)?;
        let alive = Arc::new(AtomicBool::new(true));
        let route_alive = alive.clone();
        let service_name = self.service.clone();
        let peer = upgrade.peer.clone().map(|mut peer| {
            peer.endpoint = Some(endpoint);
            peer
        });
        let stop = upgrade.client.stop.clone();
        let services = upgrade.client.services.clone();
        let sockets = active_sockets.clone();
        server.start_socket_worker(Arc::new(move |job| {
            sockets.fetch_add(1, Ordering::AcqRel);
            let _guard = ActiveSocketGuard(sockets.clone());
            let connection = job.accept_until(endpoint.ip(), &stop, &route_alive)?;
            stop.check()?;
            anyhow::ensure!(
                route_alive.load(Ordering::Acquire) && services.accepts(&service_name),
                "P2P 路由已撤销"
            );
            services.serve_socket(P2pSocket {
                connection,
                service_name: service_name.clone(),
                peer: peer.clone(),
                route_alive: route_alive.clone(),
            })
        }))?;
        self.channel = Some(Channel { server, alive });
        Ok(())
    }

    fn open_private(
        &mut self,
        session: &mut XiaomiKcpSession,
        upgrade: &Upgrade,
        endpoint: SocketAddr,
        bytes: &[u8],
        active_sockets: &Arc<AtomicUsize>,
    ) -> anyhow::Result<()> {
        // 部分对端仅在引入后才发送 ChannelProtocol，首包私有数据可能是业务 JSON。
        if let Some(server) = ChannelRpcServer::from_optional_private_data(bytes)? {
            self.open(
                session,
                upgrade,
                endpoint,
                TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2,
                server,
                active_sockets,
            )?;
        }
        Ok(())
    }
}

pub(super) struct Routes<'a> {
    upgrade: &'a Upgrade,
    endpoint: SocketAddr,
    routes: HashMap<u32, Route>,
    active_sockets: Arc<AtomicUsize>,
}

impl<'a> Routes<'a> {
    pub fn new(upgrade: &'a Upgrade, endpoint: SocketAddr) -> Self {
        let primary = Route {
            local: upgrade.local_id,
            remote: upgrade.peer_id,
            service: upgrade.request.service_name.clone(),
            channel: None,
        };
        Self {
            upgrade,
            endpoint,
            routes: HashMap::from([(upgrade.id, primary)]),
            active_sockets: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn has_primary(&self) -> bool {
        self.routes.contains_key(&self.upgrade.id)
    }

    pub fn has_active_sockets(&self) -> bool {
        self.active_sockets.load(Ordering::Acquire) > 0
    }

    pub fn open_primary(&mut self, session: &mut XiaomiKcpSession) -> anyhow::Result<()> {
        let upgrade = self.upgrade;
        let active_sockets = &self.active_sockets;
        if let Some(route) = self
            .routes
            .get_mut(&upgrade.id)
            .filter(|r| r.channel.is_none())
        {
            route.open_private(
                session,
                upgrade,
                self.endpoint,
                &upgrade.request.private_data,
                active_sockets,
            )?;
        }
        Ok(())
    }

    fn local_address(&self, id: u32) -> Option<u8> {
        if let Some(route) = self.routes.get(&id) {
            return Some(route.local);
        }
        if id == 0 || id == self.upgrade.id {
            return None;
        }
        (2..=u8::MAX).find(|&local| {
            local != self.upgrade.local_id
                && !self.routes.values().any(|route| route.local == local)
        })
    }

    /// 只有由现有路由消费或通过服务准入的帧才能推进引入和空闲计时。
    pub fn control(
        &mut self,
        session: &mut XiaomiKcpSession,
        frame: &LogiConnFrame,
    ) -> anyhow::Result<bool> {
        let upgrade = self.upgrade;
        let id = frame.logi_conn_id;
        let Ok(inner) = decode_protocol_logical_frame(frame, Some(&upgrade.keys)) else {
            return Ok(false);
        };
        if matches!(inner.frame, Some(Frame::Disconnect(_))) {
            if self.routes.get(&id).is_some_and(|route| {
                (frame.remote_id == 0 || frame.remote_id == u32::from(route.local))
                    && (frame.local_id == 0 || frame.local_id == u32::from(route.remote))
            }) {
                self.routes.remove(&id);
                return Ok(true);
            }
            return Ok(false);
        }
        let Some(local) = self.local_address(id) else {
            return Ok(false);
        };
        if frame.remote_id != 0 && frame.remote_id != u32::from(local) {
            return Ok(false);
        }
        let Ok(remote) = u8::try_from(frame.local_id) else {
            return Ok(false);
        };
        if remote == 0 {
            return Ok(false);
        }
        let mut reciprocal = None;
        let request = match inner.frame {
            Some(Frame::SyncInfo(sync)) => {
                let embedded = embedded_request(&sync, &upgrade.keys);
                if !sync.field8_unknown.is_empty() && embedded.is_none() {
                    return Ok(false);
                }
                reciprocal = Some(encode_quick_reciprocal_sync_info(
                    local,
                    remote,
                    id,
                    &upgrade.uid,
                    &sync.service_name,
                    sync.device_key.max(1),
                    &upgrade.credential,
                    &upgrade.keys,
                    sync.timeout,
                    sync.trust_level,
                )?);
                match embedded.and_then(|inner| inner.frame) {
                    Some(Frame::Request(request)) => request,
                    _ => LogiConnRequestFrame {
                        service_name: sync.service_name,
                        ..Default::default()
                    },
                }
            }
            Some(Frame::Request(request)) => request,
            _ => {
                if let Some(route) = self.routes.get_mut(&id) {
                    route.remote = remote;
                    return Ok(true);
                }
                return Ok(false);
            }
        };
        let existing = self.routes.get(&id);
        let service = if request.service_name.is_empty() {
            let Some(route) = existing else {
                return Ok(false);
            };
            route.service.clone()
        } else {
            request.service_name
        };
        if existing.is_some_and(|r| r.service != service)
            || !upgrade.client.services.accepts(&service)
        {
            return Ok(false);
        }
        if let Some(reciprocal) = reciprocal {
            session.send_message(&encode_trans_packet(
                TRANS_DATA_TYPE_LOGICAL_PROTOCOL,
                &reciprocal,
            )?)?;
        }
        session.send_message(&encode_logical_transport_packet(
            local,
            remote,
            id,
            &accepted_response(),
            Some(&upgrade.keys),
        )?)?;
        let route = self.routes.entry(id).or_insert(Route {
            local,
            remote,
            service,
            channel: None,
        });
        route.remote = remote;
        route.open_private(
            session,
            upgrade,
            self.endpoint,
            &request.private_data,
            &self.active_sockets,
        )?;
        Ok(true)
    }

    pub fn payload(
        &mut self,
        session: &mut XiaomiKcpSession,
        kind: u8,
        data: &[u8],
    ) -> anyhow::Result<bool> {
        let upgrade = self.upgrade;
        let keys = &upgrade.keys;
        let decoded = if kind == TRANS_DATA_TYPE_LOGICAL_PAYLOAD {
            decode_connected_payload(data, keys)
        } else {
            decode_connected_raw_payload_v2(data, keys)
                .or_else(|_| decode_connected_payload_v2(data, keys))
        };
        let Ok((dest, clear)) = decoded else {
            return Ok(false);
        };
        let Some((&id, route)) = self
            .routes
            .iter_mut()
            .find(|(_, route)| route.local == dest)
        else {
            return Ok(false);
        };
        if !upgrade.client.services.accepts(&route.service) {
            return Ok(false);
        }
        match ChannelRpcServer::from_channel_protocol_request(&clear) {
            Ok(Some(server)) => {
                route.open(
                    session,
                    upgrade,
                    self.endpoint,
                    kind,
                    server,
                    &self.active_sockets,
                )?;
                return Ok(true);
            }
            Err(_) => return Ok(false),
            Ok(None) => {}
        }
        let proxy = route.channel.as_ref().and_then(|channel| {
            channel
                .server
                .decode_external_data(&clear)
                .map(|body| (&channel.server, body))
        });
        let response = upgrade.client.inline.dispatch(
            InlineRouteContext {
                service_name: &route.service,
                peer: upgrade.peer.as_ref(),
                // BLE 快连凭据用于线路协商，不能据此授权业务免确认。
                authenticated_account: None,
                channel_id: id,
                medium: MediumKind::WifiP2p,
            },
            proxy
                .as_ref()
                .map_or(clear.as_slice(), |(_, body)| body.as_slice()),
            || {
                crate::transport::p2p::confirmation_route_alive(
                    session,
                    keys,
                    route.local,
                    id,
                    &upgrade.client.stop,
                )
            },
        );
        if let Some(response) = response {
            if let Some((server, _)) = proxy {
                for packet in server.encode_external_data_packets(&response)? {
                    route.send(session, upgrade, kind, &packet)?;
                }
            } else {
                route.send(session, upgrade, kind, &response)?;
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{client, frame, keys, request};
    use super::*;
    use crate::{
        channel_rpc::ChannelRpcClient,
        wire::{
            kcp::XiaomiKcpListener,
            netbus_frame::{disconnect_inner_frame, request_inner_frame},
        },
    };

    #[test]
    fn secondary_route_owns_its_port_and_cannot_replace_or_close_primary() {
        let listener = XiaomiKcpListener::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let endpoint = listener.local_addr().unwrap();
        let mut session = XiaomiKcpSession::connect(endpoint).unwrap();
        let channel = ChannelRpcClient::new();
        let upgrade = Upgrade {
            client: client(),
            config: Default::default(),
            p2p_required_on_lan: false,
            wire_service: "fixture.primary".into(),
            local_id: 3,
            peer_id: 8,
            id: 77,
            short_id: "AABBCCDD".into(),
            name: "fixture".into(),
            local_device_type: 4,
            uid: "fixture".into(),
            credential: vec![],
            keys: keys(),
            peer: None,
            request: request(
                "fixture.primary",
                channel.connection_private_data("fixture", 2, 2),
            ),
            role_pair_type: 1,
        };
        let mut routes = Routes::new(&upgrade, endpoint);
        routes.open_primary(&mut session).unwrap();
        let primary = routes.routes[&77].channel.as_ref().unwrap().alive.clone();
        let inner = request_inner_frame(request("fixture.secondary", Vec::new()));
        assert!(!routes
            .control(&mut session, &frame(9, 3, 77, inner.clone()))
            .unwrap());
        assert!(!routes
            .control(&mut session, &frame(9, 3, 78, inner.clone()))
            .unwrap());
        assert!(routes
            .control(&mut session, &frame(9, 0, 78, inner.clone()))
            .unwrap());
        assert!(routes
            .control(&mut session, &frame(9, 2, 78, inner))
            .unwrap());
        assert_eq!(routes.routes[&78].local, 2);
        assert_eq!(routes.routes[&77].remote, 8);
        let request = ChannelRpcClient::new()
            .peer_port_request_protocol()
            .unwrap();
        let payload = |dest| encode_connected_payload_v2(dest, &request, &keys()).unwrap();
        let kind = TRANS_DATA_TYPE_LOGICAL_PAYLOAD_V2;
        assert!(!routes.payload(&mut session, kind, &payload(5)).unwrap());
        assert!(routes.payload(&mut session, kind, &payload(2)).unwrap());
        let secondary = routes.routes[&78].channel.as_ref().unwrap().alive.clone();
        assert!(routes.payload(&mut session, kind, &payload(2)).unwrap());
        assert!(secondary.load(Ordering::Acquire));
        let disconnect = disconnect_inner_frame(Default::default());
        assert!(!routes
            .control(&mut session, &frame(9, 3, 77, disconnect.clone()))
            .unwrap());
        assert!(routes
            .control(&mut session, &frame(9, 2, 78, disconnect))
            .unwrap());
        assert!(routes.has_primary());
        assert!(!secondary.load(Ordering::Acquire));
        assert!(primary.load(Ordering::Acquire));
        drop(routes);
        assert!(!primary.load(Ordering::Acquire));
    }
}
