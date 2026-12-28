//! Session-side medium upgrade (both PC-initiated and phone-initiated GC flows):
//! join the phone GO (or resolve LAN), authenticate the secondary physical link,
//! and retain the temporary P2P handle for the session lifetime.
use crate::{
    Result,
    protocol::messages::upgrade::UpgradeFrame,
    session::{Session, SessionEvent, wait_cancelled},
    transport::upgrade::{UpgradeClient, UpgradeTarget, WifiGroup},
};
use anyhow::{Context, bail, ensure};
use std::{sync::Arc, time::Duration};
use tokio::sync::{broadcast, watch};

impl UpgradeClient {
    /// Upgrade an authenticated session (over BLE or LAN) to the requested target medium.
    /// Cancels link negotiation and tears down any in-progress P2P group immediately when
    /// `cancelled` becomes `true`.
    pub async fn upgrade_to(
        &self,
        session: &Session,
        target: UpgradeTarget,
        timeout: Duration,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<()> {
        ensure!(!*cancelled.borrow(), "connection cancelled");
        let deadline = tokio::time::Instant::now() + timeout;
        let mut events = session.events();
        let query = self.query(target);
        let logical_id = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => {
                let _ = session.cancel_active_link_upgrade().await;
                bail!("connection cancelled");
            }
            result = session.begin_link_upgrade(
                &query,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            ) => match result {
                Ok(id) => id,
                Err(error) => {
                    session.report_failure("link-upgrade", format!("{error:#}"));
                    return Err(error);
                }
            }
        };
        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            bail!("connection cancelled");
        }
        tracing::info!(
            "[nearby] session={} upgrade server query sent: target={target:?} full={logical_id}",
            session.log_id()
        );
        let offer = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
            result = tokio::time::timeout_at(deadline, async {
                loop {
                    match events.recv().await {
                        Ok(SessionEvent::LinkUpgrade { full, frame, .. }) if full == logical_id => {
                            if let Some(group) = Self::server_available(&frame)? {
                                return Ok(group);
                            }
                            let parsed = UpgradeFrame::decode(&frame)?;
                            tracing::info!(
                                "[nearby] P2P negotiation frame received: type={} ({:?})",
                                parsed.kind,
                                parsed.kind_enum()
                            );
                        }
                        Ok(SessionEvent::LinkUpgradeFailed { full, reason })
                            if full == logical_id =>
                        {
                            bail!("P2P negotiation failed: {reason}");
                        }
                        Ok(SessionEvent::Disconnected(reason)) => {
                            bail!("connection disconnected: {reason}");
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                "[nearby] session={} upgrade event stream lagged by {skipped}; continuing",
                                session.log_id()
                            );
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            bail!("session event stream closed");
                        }
                        Ok(_) => {}
                    }
                }
            }) => result
                .context("timed out waiting for phone P2P service config")
                .and_then(|result| result),
        };

        let group = match offer {
            Ok(group) => group,
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                session.report_failure("link-upgrade", format!("{error:#}"));
                return Err(error);
            }
        };
        self.attach_offer(session, logical_id, group, events, deadline, cancelled)
            .await
    }

    /// Spawn a background watcher that consumes phone-initiated `SERVER_AVAILABLE`
    /// offers (`!outgoing`) on this session and drives the GC join + physical upgrade.
    pub fn spawn_inbound_handler(
        self: Arc<Self>,
        session: Session,
        timeout: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let events = session.events();
        self.spawn_inbound_handler_with(session, events, timeout)
    }

    pub(crate) fn spawn_inbound_handler_with(
        self: Arc<Self>,
        session: Session,
        mut events: broadcast::Receiver<SessionEvent>,
        timeout: Duration,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::LinkUpgrade {
                        full,
                        outgoing: false,
                        frame,
                        ..
                    }) => match Self::server_available(&frame) {
                        Ok(Some(group)) => {
                            let deadline = tokio::time::Instant::now() + timeout;
                            let watch_events = session.events();
                            let (_cancel, cancelled) = watch::channel(false);
                            if let Err(error) = self
                                .attach_offer(
                                    &session,
                                    full,
                                    group,
                                    watch_events,
                                    deadline,
                                    cancelled,
                                )
                                .await
                            {
                                tracing::warn!(
                                    "[nearby] session={} inbound P2P upgrade failed full={full}: {error:#}",
                                    session.log_id()
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(
                                "[nearby] session={} inbound upgrade offer decode failed full={full}: {error:#}",
                                session.log_id()
                            );
                            let _ = session.cancel_link_upgrade(full).await;
                        }
                    },
                    Ok(SessionEvent::Disconnected(_))
                    | Err(broadcast::error::RecvError::Closed) => {
                        break;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    _ => {}
                }
            }
        })
    }

    /// Shared GC join + secondary physical attachment used by both outbound and inbound flows.
    async fn attach_offer(
        &self,
        session: &Session,
        logical_id: u32,
        group: WifiGroup,
        mut events: broadcast::Receiver<SessionEvent>,
        deadline: tokio::time::Instant,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<()> {
        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            bail!("connection cancelled");
        }
        let introduction = self.introduction(session.account().short_id().as_bytes(), &group);
        let endpoint = group.endpoint;
        let medium = group.medium.value();
        let is_p2p = group.medium.is_p2p();
        let joined = tokio::time::timeout_at(deadline, async {
            let joining = self.join_group(
                &group,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            );
            tokio::pin!(joining);
            loop {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancelled) => bail!("connection cancelled"),
                    result = &mut joining => return result,
                    event = events.recv() => match event {
                        Ok(SessionEvent::LinkUpgradeFailed { full, reason }) if full == logical_id => {
                            bail!("phone terminated upgrade while joining P2P group: {reason}");
                        }
                        Ok(SessionEvent::Disconnected(reason)) => {
                            bail!("connection ended while joining P2P group: {reason}");
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(
                                "[nearby] session={} P2P join event stream lagged by {skipped}; continuing",
                                session.log_id()
                            );
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            bail!("session event stream closed while joining P2P group");
                        }
                        Ok(_) => {}
                    },
                }
            }
        })
        .await
        .context("timed out waiting to join P2P group")
        .and_then(|result| result);

        let (direct_group, local_ip) = match joined {
            Ok(pair) => pair,
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                session.report_failure("link-upgrade", format!("{error:#}"));
                return Err(error);
            }
        };

        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            if let Some(group) = direct_group {
                let _ = group.close().await;
            }
            bail!("connection cancelled");
        }

        let bind_iface = direct_group.as_ref().map(|g| g.interface());
        let socket = match hyperclix_media::net::bind_udp(local_ip, 0, bind_iface)
            .await
            .context("bind secondary KCP local port")
        {
            Ok(socket) => Arc::new(socket),
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                if let Some(group) = direct_group {
                    let _ = group.close().await;
                }
                session.report_failure("link-attach", format!("{error:#}"));
                return Err(error);
            }
        };
        let tunnel_port = match is_p2p
            .then(|| socket.local_addr().map(|a| a.port()))
            .transpose()
        {
            Ok(port) => port,
            Err(error) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                if let Some(group) = direct_group {
                    let _ = group.close().await;
                }
                let err = anyhow::Error::new(error).context("read secondary KCP local port");
                session.report_failure("link-attach", format!("{err:#}"));
                return Err(err);
            }
        };

        if *cancelled.borrow() {
            let _ = session.cancel_link_upgrade(logical_id).await;
            if let Some(group) = direct_group {
                let _ = group.close().await;
            }
            bail!("connection cancelled");
        }

        // Hand `direct_group` ownership to PhysicalActor BEFORE sending PhysicalSync so
        // `p2p_iface()` is already populated for initial P2P SDK binds and cancellation
        // cannot tear down a committed secondary link.
        let result = tokio::select! {
            biased;
            res = tokio::time::timeout_at(
                deadline,
                session.upgrade_physical(crate::session::UpgradePhysicalParams {
                    io: crate::transport::lan::PhysicalIo {
                        socket,
                        peer: std::net::SocketAddr::from(endpoint),
                    },
                    medium,
                    full: logical_id,
                    introduction,
                    tunnel_port,
                    local: local_ip,
                    peer: *endpoint.ip(),
                    direct_group,
                    server: false,
                    initial_dgram: None,
                    timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
                }),
            ) => res
                .context("timed out waiting for secondary link authentication and readiness")
                .and_then(|result| result),
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
        };

        if let Err(error) = result {
            session.report_failure("link-attach", format!("{error:#}"));
            let _ = session.cancel_link_upgrade(logical_id).await;
            return Err(error);
        }
        tracing::info!(
            "[nearby] session={} medium upgrade complete: full={logical_id} local={local_ip} peer={endpoint}",
            session.log_id()
        );
        if let Err(error) = session.publish_camera_services().await {
            tracing::debug!(
                "[nearby] session={} publish camera services after upgrade: {error:#}",
                session.log_id()
            );
        }
        Ok(())
    }

    /// Upgrade an authenticated Windows session (e.g. over BLE on an isolated
    /// campus Wi-Fi) by hosting a concurrent WinRT Wi-Fi Direct Group Owner
    /// (`PC = GO`, `Phone = GC`) on 5 GHz Channel 149 (via Intel PIE when
    /// available) so neither side drops its primary Wi-Fi connection.
    #[cfg(target_os = "windows")]
    pub async fn upgrade_as_go(
        &self,
        session: &Session,
        timeout: Duration,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<()> {
        use crate::protocol::messages::upgrade as upg;
        use crate::transport::upgrade::{DirectGroup, WinDirectGo};
        use rand::Rng as _;

        ensure!(!*cancelled.borrow(), "connection cancelled");
        let deadline = tokio::time::Instant::now() + timeout;
        let short_id_lower = session.account().short_id().to_ascii_lowercase();
        let digits: u32 = rand::thread_rng().gen_range(1_000_000_000..=2_147_483_647);
        let ssid = format!("DIRECT-{short_id_lower}-{digits}");

        let mut go = WinDirectGo::start_with_mode(
            "wfd-intensive",
            Some(ssid),
            Duration::from_secs(10),
        )
        .await
        .context("start Windows concurrent Wi-Fi Direct GO")?;
        let local_ip = go.local_ip();
        let channel = go.operating_channel().map(u32::from).unwrap_or(149);
        let p2p_mac = crate::transport::upgrade::detect_windows_p2p_mac(Some(local_ip))
            .unwrap_or_else(|| self.address().to_owned());
        let socket = match tokio::net::UdpSocket::bind((local_ip, 0))
            .await
            .context("bind Windows P2P GO KCP UDP port")
        {
            Ok(sock) => sock,
            Err(err) => {
                go.stop();
                return Err(err);
            }
        };
        let kcp_port = socket.local_addr()?.port();
        tracing::info!(
            target: "direct",
            "[direct] session={} Windows concurrent GO ready: ssid={} local={}:{} channel={} mac={}",
            session.log_id(),
            go.ssid(),
            local_ip,
            kcp_port,
            channel,
            p2p_mac
        );

        let mut events = session.events();
        let query = upg::query_go(&p2p_mac);
        let logical_id = match tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
            res = session.begin_link_upgrade(
                &query,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            ) => res,
        } {
            Ok(id) => id,
            Err(err) => {
                go.stop();
                session.report_failure("link-upgrade", format!("{err:#}"));
                return Err(err);
            }
        };

        let server_reply = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
            res = tokio::time::timeout_at(deadline, async {
                loop {
                    match events.recv().await {
                        Ok(SessionEvent::LinkUpgrade { full, .. }) if full == logical_id => {
                            return Ok(());
                        }
                        Ok(SessionEvent::LinkUpgradeFailed { full, reason }) if full == logical_id => {
                            bail!("phone rejected P2P GO query: {reason}");
                        }
                        Ok(SessionEvent::Disconnected(reason)) => {
                            bail!("connection disconnected: {reason}");
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => {
                            bail!("session event stream closed");
                        }
                        Ok(_) => {}
                    }
                }
            }) => res
                .context("timed out waiting for phone GO query reply")
                .and_then(|r| r),
        };
        if let Err(err) = server_reply {
            let _ = session.cancel_link_upgrade(logical_id).await;
            go.stop();
            session.report_failure("link-upgrade", format!("{err:#}"));
            return Err(err);
        }

        let server_available = upg::server_available_p2p(
            session.account().short_id().as_bytes(),
            go.ssid(),
            go.password(),
            channel,
            local_ip,
            kcp_port,
            &p2p_mac,
        );
        // Envelope 1 = Ack(status_code = None), verified to enter phone's P2P GC state machine.
        if let Err(err) = session
            .send_link_upgrade_frame(logical_id, &server_available, 1)
            .await
        {
            let _ = session.cancel_link_upgrade(logical_id).await;
            go.stop();
            session.report_failure("link-upgrade", format!("{err:#}"));
            return Err(err);
        }

        let mut first_buf = vec![0u8; 4096];
        let accepted = tokio::select! {
            biased;
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
            res = tokio::time::timeout_at(deadline, async {
                loop {
                    tokio::select! {
                        biased;
                        rx = socket.recv_from(&mut first_buf) => {
                            let (len, peer_addr) = rx.context("recv first P2P KCP datagram")?;
                            return Ok((first_buf[..len].to_vec(), peer_addr));
                        }
                        ev = events.recv() => match ev {
                            Ok(SessionEvent::LinkUpgradeFailed { full, reason }) if full == logical_id => {
                                bail!("phone failed to join PC GO: {reason}");
                            }
                            Ok(SessionEvent::Disconnected(reason)) => {
                                bail!("connection disconnected while awaiting phone P2P: {reason}");
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => {
                                bail!("session event stream closed");
                            }
                            Ok(_) => {}
                        },
                    }
                }
            }) => res
                .context("timed out waiting for phone to connect to Windows P2P GO")
                .and_then(|r| r),
        };
        let (initial_dgram, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                go.stop();
                session.report_failure("link-attach", format!("{err:#}"));
                return Err(err);
            }
        };
        let peer_ip = match peer_addr.ip() {
            std::net::IpAddr::V4(ip) => ip,
            std::net::IpAddr::V6(_) => {
                let _ = session.cancel_link_upgrade(logical_id).await;
                go.stop();
                bail!("unexpected IPv6 peer address on P2P GO link");
            }
        };
        socket
            .connect(peer_addr)
            .await
            .context("connect Windows P2P GO UDP socket to peer")?;
        tracing::info!(
            target: "direct",
            "[direct] session={} phone attached to Windows P2P GO: {} -> {} ({} initial bytes)",
            session.log_id(),
            local_ip,
            peer_addr,
            initial_dgram.len()
        );

        let direct_group = DirectGroup::from_win_go(go);
        let result = tokio::select! {
            biased;
            res = tokio::time::timeout_at(
                deadline,
                session.upgrade_physical(crate::session::UpgradePhysicalParams {
                    io: crate::transport::lan::PhysicalIo {
                        socket: Arc::new(socket),
                        peer: peer_addr,
                    },
                    medium: crate::session::MEDIUM_P2P,
                    full: logical_id,
                    introduction: Vec::new(),
                    tunnel_port: None,
                    local: local_ip,
                    peer: peer_ip,
                    direct_group: Some(direct_group),
                    server: true,
                    initial_dgram: Some(initial_dgram),
                    timeout: deadline.saturating_duration_since(tokio::time::Instant::now()),
                }),
            ) => res
                .context("timed out waiting for P2P PhysicalSync/ClientIntroduction handshake")
                .and_then(|r| r),
            _ = wait_cancelled(&mut cancelled) => Err(anyhow::anyhow!("connection cancelled")),
        };
        if let Err(err) = result {
            session.report_failure("link-attach", format!("{err:#}"));
            let _ = session.cancel_link_upgrade(logical_id).await;
            return Err(err);
        }
        tracing::info!(
            target: "direct",
            "[direct] session={} Windows concurrent P2P GO upgrade complete: {} <-> {} (ch={})",
            session.log_id(),
            local_ip,
            peer_addr,
            channel
        );
        if let Err(error) = session.publish_camera_services().await {
            tracing::debug!(
                "[nearby] session={} publish camera services after P2P GO upgrade: {error:#}",
                session.log_id()
            );
        }
        Ok(())
    }
}
