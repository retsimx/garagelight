//! MQTT telemetry over WiFi (GL-8, retsimx/garagelight#9).
//!
//! One task owns one long-lived [`minimq::Session`] for the life of the program.
//! Each reconnect attempt opens a fresh [`TcpSocket`] and a fresh `Connection`;
//! the `Session` and its task-local packet buffers survive broker restarts, so
//! a deploy never needs a device reboot. Telemetry is best-effort: it is spawned
//! after the control path and WiFi, and never resets the device directly
//! (sustained outages are supervised centrally by [`crate::health`]).
//!
//! # Buffer sizing (design 010 section 4.4)
//!
//! `minimq`'s model: RX holds one inbound packet; TX holds outbound encodes plus
//! the CONNECT workspace plus retained in-flight session state.
//!
//! - `RX_BYTES = 256` holds the largest inbound packet, a `garagelight/reset`
//!   `PUBLISH`: fixed header (<= 5) + topic (2 + 16) + properties (1) +
//!   payload (<= ~200) + varint margin. Operators may send arbitrary reset
//!   payloads; a larger one yields a clean `ResourceError`/disconnect, not
//!   corruption.
//! - `TX_BYTES = 640` holds the CONNECT workspace (~50 B) + the retained
//!   SUBSCRIBE (~25 B) + the QoS-0 publish scratch (`MAX_FIXED_HEADER_SIZE` +
//!   topic + the larger 336-byte diagnostic payload) + reconnect headroom. QoS 0
//!   carries no replay state, but the SUBSCRIBE is retained until SUBACK; 640 is
//!   sized for the largest single diagnostic encode and reconnect state.

use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_net::tcp::TcpSocket;
use embassy_net::{IpAddress, IpEndpoint, Stack};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use minimq::{Buffers, ConfigBuilder, ConnectEvent, Publication, QoS, Session, TopicFilter};

use garagelight_core::contract::MQTT_TOPIC;
use garagelight_core::telemetry::{
    self, classify_inbound, diag_publish_due, encode_diag, encode_sample, Inbound,
    LampDiagnosticSnapshot, DIAG_INTERVAL_MS, DIAG_TOPIC, KEEPALIVE_SECS, MAX_DIAG_PAYLOAD,
    MAX_SAMPLE_PAYLOAD, RESET_TOPIC,
};
use garagelight_core::wifi::RejoinCounter;

use crate::{logln, secrets, sensors, update};

const RX_BYTES: usize = 256;
const TX_BYTES: usize = 640;
const TCP_RX_BYTES: usize = 512;
const TCP_TX_BYTES: usize = 512;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_KEEPALIVE: Duration = Duration::from_secs(15);
const TCP_TIMEOUT: Duration = Duration::from_secs(45);
const TICK: Duration = Duration::from_secs(1);
const HEARTBEAT_POLL_TICKS: u32 = 60;

/// Bound on polls spent waiting for the SUBSCRIBE `Op` to complete.
const SUBSCRIBE_POLL_LIMIT: u32 = 8;

/// Reconnect backoff: 1s doubling to a 60s ceiling, reset on a clean disconnect
/// (mirrors `net.rs`).
const BACKOFF_INITIAL_SECS: u64 = 1;
const BACKOFF_MAX_SECS: u64 = 60;

/// Reason a connection attempt ended, logged and used by the supervisor.
type SessionEnd = &'static str;

/// True while an MQTT session is connected to the broker, cleared when
/// `connect_and_run` returns (GL-11).
static CONNECTED: AtomicBool = AtomicBool::new(false);

/// Whether the MQTT session is currently connected to the broker.
pub fn connected() -> bool {
    CONNECTED.load(Ordering::Relaxed)
}

/// Spawn the telemetry task, passing it the `Copy` network handle.
pub fn spawn(spawner: Spawner, stack: Stack<'static>) {
    spawner.spawn(telemetry_task(stack).unwrap());
}

#[embassy_executor::task]
async fn telemetry_task(stack: Stack<'static>) -> ! {
    let mut rx = [0u8; RX_BYTES];
    let mut tx = [0u8; TX_BYTES];

    // A unique client id per device. A shared id makes the broker kick one
    // device off whenever another connects, so two units flap each other off
    // the broker. Derive it from the WiFi MAC.
    let embassy_net::HardwareAddress::Ethernet(mac) = stack.hardware_address();
    let mac = mac.0;
    let mut client_id: heapless::String<40> = heapless::String::new();
    let _ = write!(
        client_id,
        "garagelight-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    );

    let mut session = Session::new(
        ConfigBuilder::new(Buffers::new(&mut rx, &mut tx))
            .client_id(client_id.as_str())
            .unwrap()
            .keepalive_interval(KEEPALIVE_SECS),
    );

    let mut backoff_secs = BACKOFF_INITIAL_SECS;
    let mut rejoin_counter = RejoinCounter::new();
    loop {
        // Wait for DHCP before spending a connect attempt on an unconfigured link.
        stack.wait_config_up().await;
        let healthy = match connect_and_run(&mut session, stack).await {
            Ok(healthy) => healthy,
            Err(reason) => {
                logln!("mqtt_session_end err={}", reason);
                false
            }
        };
        if healthy {
            backoff_secs = BACKOFF_INITIAL_SECS;
            rejoin_counter.reset();
        } else if rejoin_counter.record_failure() {
            // Repeated connect failures (including immediate post-CONNACK
            // disconnects) can mean a dead-but-associated link that link state
            // alone never reports; ask the net supervisor to rejoin.
            crate::net::request_rejoin();
            logln!("mqtt_rejoin_requested");
            rejoin_counter.reset();
        }
        logln!("mqtt_retry_in_s={}", backoff_secs);
        Timer::after(Duration::from_secs(backoff_secs)).await;
        backoff_secs = core::cmp::min(backoff_secs * 2, BACKOFF_MAX_SECS);
    }
}

/// Record confirmed MQTT liveness and reset the idle poll tick counter.
fn record_mqtt_liveness(session_healthy: &mut bool, poll_ticks: &mut u32) {
    crate::health::heartbeat_mqtt();
    *session_healthy = true;
    *poll_ticks = 0;
}

fn diagnostic_snapshot(fault_entries: u32) -> LampDiagnosticSnapshot<'static> {
    LampDiagnosticSnapshot::new(
        crate::VERSION,
        Instant::now().as_millis() / 1000,
        crate::health::rx_facts(),
        crate::health::lamp_applied(),
        fault_entries,
        crate::lamp::fault_reason(),
        crate::health::ble_errs(),
        crate::health::reset_reason(),
        crate::health::reboot_reason(),
        crate::lamp::posted_generation(),
        crate::lamp::applied_generation(),
        crate::health::lamp_loops(),
        crate::health::apply_timeouts(),
        crate::health::last_fault(),
    )
}

/// Open one TCP connection, handshake, subscribe (on a fresh session) and drive
/// the poll/publish loop until the connection ends. Returns `Ok(true)` if the
/// session proved healthy via at least one MQTT heartbeat before disconnecting,
/// or `Ok(false)` if it disconnected before any progress. The `Session` is
/// borrowed, so it persists across attempts.
async fn connect_and_run(
    session: &mut Session<'_>,
    stack: Stack<'static>,
) -> Result<bool, SessionEnd> {
    CONNECTED.store(false, Ordering::Relaxed);
    let result = run_session(session, stack).await;
    CONNECTED.store(false, Ordering::Relaxed);
    result
}

/// One session attempt; see [`connect_and_run`].
async fn run_session(session: &mut Session<'_>, stack: Stack<'static>) -> Result<bool, SessionEnd> {
    let (addr, port) = telemetry::parse_broker(secrets::MQTT_BROKER).ok_or_else(|| {
        logln!("mqtt_broker_invalid");
        "broker_invalid"
    })?;

    let mut tcp_rx = [0u8; TCP_RX_BYTES];
    let mut tcp_tx = [0u8; TCP_TX_BYTES];
    let mut socket = TcpSocket::new(stack, &mut tcp_rx, &mut tcp_tx);
    socket.set_keep_alive(Some(TCP_KEEPALIVE));
    socket.set_timeout(Some(TCP_TIMEOUT));
    let endpoint = IpEndpoint::new(IpAddress::Ipv4(addr), port);

    match with_timeout(CONNECT_TIMEOUT, socket.connect(endpoint)).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            logln!("mqtt_connect_failed");
            return Err("connect_failed");
        }
        Err(_) => {
            logln!("mqtt_connect_timeout");
            return Err("connect_timeout");
        }
    }

    let mut conn = match with_timeout(HANDSHAKE_TIMEOUT, session.connect(socket)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(_)) => {
            logln!("mqtt_handshake_failed");
            return Err("handshake_failed");
        }
        Err(_) => {
            logln!("mqtt_handshake_timeout");
            return Err("handshake_timeout");
        }
    };
    logln!("mqtt_connected");

    match conn.connect_event() {
        ConnectEvent::Connected => {
            CONNECTED.store(true, Ordering::Relaxed);
            let filters = [TopicFilter::new(RESET_TOPIC)];
            let op = match with_timeout(IO_TIMEOUT, conn.subscribe(&filters, &[])).await {
                Ok(Ok(op)) => op,
                Ok(Err(_)) => {
                    logln!("mqtt_subscribe_failed");
                    return Err("subscribe_failed");
                }
                Err(_) => {
                    logln!("mqtt_subscribe_timeout");
                    return Err("subscribe_timeout");
                }
            };
            // Drive the SUBACK to completion before entering the steady-state
            // loop. Bounded so a silent broker cannot stall the task.
            let mut polls = 0;
            while !conn.is_complete(&op)
                && !conn.is_invalidated(&op)
                && polls < SUBSCRIBE_POLL_LIMIT
            {
                match with_timeout(TICK, conn.poll()).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(minimq::Error::Disconnected)) => {
                        logln!("mqtt_disconnected");
                        return Ok(false);
                    }
                    Ok(Err(_)) => {
                        logln!("mqtt_error");
                        return Err("subscribe_poll");
                    }
                    Err(_) => {}
                }
                polls += 1;
            }
            if conn.is_complete(&op) {
                logln!("mqtt_subscribed");
            } else {
                logln!("mqtt_subscribe_incomplete");
            }
        }
        // A resumed session already has the broker-side subscription.
        ConnectEvent::Reconnected => {
            CONNECTED.store(true, Ordering::Relaxed);
            logln!("mqtt_reconnected");
        }
    }

    let mut session_healthy = false;
    let mut poll_ticks: u32 = 0;
    let mut diag_period_started = Instant::now();
    let mut last_diag_fault_entries = crate::health::fault_entries();
    let mut diag_initial_pending = true;
    loop {
        let fault_entries = crate::health::fault_entries();
        let elapsed_period_ms = diag_period_started.elapsed().as_millis();
        let periodic_due = elapsed_period_ms >= DIAG_INTERVAL_MS;
        if diag_initial_pending
            || diag_publish_due(elapsed_period_ms, last_diag_fault_entries, fault_entries)
        {
            let snapshot = diagnostic_snapshot(fault_entries);
            let mut payload = [0u8; MAX_DIAG_PAYLOAD];
            let len = encode_diag(snapshot, &mut payload).ok_or_else(|| {
                logln!("mqtt_diag_encode_failed");
                "diag_encode_failed"
            })?;
            let publication = Publication::new(DIAG_TOPIC, &payload[..len]).qos(QoS::AtMostOnce);
            match with_timeout(IO_TIMEOUT, conn.publish(publication)).await {
                Ok(Ok(_)) => {
                    record_mqtt_liveness(&mut session_healthy, &mut poll_ticks);
                    diag_initial_pending = false;
                    last_diag_fault_entries = fault_entries;
                    if periodic_due {
                        diag_period_started = Instant::now();
                    }
                }
                Ok(Err(minimq::PubError::Session(minimq::Error::Disconnected))) => {
                    logln!("mqtt_disconnected");
                    return Ok(session_healthy);
                }
                Ok(Err(_)) => {
                    logln!("mqtt_diag_publish_failed");
                    return Err("diag_publish");
                }
                Err(_) => {
                    logln!("mqtt_diag_publish_timeout");
                    return Err("diag_publish_timeout");
                }
            }
        }

        match with_timeout(TICK, conn.poll()).await {
            Ok(Ok(Some(msg))) => {
                record_mqtt_liveness(&mut session_healthy, &mut poll_ticks);
                match classify_inbound(msg.topic()) {
                    Inbound::RequestUpdate => {
                        logln!("mqtt_reset_received payload_len={}", msg.payload().len());
                        update::request_check();
                    }
                    Inbound::Ignore => logln!("mqtt_unknown_topic topic={}", msg.topic()),
                }
            }
            Ok(Ok(None)) => {
                record_mqtt_liveness(&mut session_healthy, &mut poll_ticks);
            }
            Ok(Err(minimq::Error::Disconnected)) => {
                logln!("mqtt_disconnected");
                return Ok(session_healthy);
            }
            Ok(Err(_)) => {
                logln!("mqtt_error");
                return Err("poll");
            }
            Err(_) => {
                poll_ticks = poll_ticks.saturating_add(1);
                if poll_ticks >= HEARTBEAT_POLL_TICKS {
                    record_mqtt_liveness(&mut session_healthy, &mut poll_ticks);
                }
            }
        }

        // Publish only when a fresh sample is waiting; a failed DHT read
        // signals nothing and is therefore never published.
        if sensors::sample_pending() {
            let sample = sensors::wait_sample().await;
            let mut payload = [0u8; MAX_SAMPLE_PAYLOAD];
            let len = encode_sample(sample, crate::VERSION, &mut payload).ok_or_else(|| {
                logln!("mqtt_encode_failed");
                "encode_failed"
            })?;
            let publication = Publication::new(MQTT_TOPIC, &payload[..len]).qos(QoS::AtMostOnce);
            match with_timeout(IO_TIMEOUT, conn.publish(publication)).await {
                Ok(Ok(_)) => {
                    record_mqtt_liveness(&mut session_healthy, &mut poll_ticks);
                }
                Ok(Err(minimq::PubError::Session(minimq::Error::Disconnected))) => {
                    logln!("mqtt_disconnected");
                    return Ok(session_healthy);
                }
                Ok(Err(_)) => {
                    logln!("mqtt_publish_failed");
                    return Err("publish");
                }
                Err(_) => {
                    logln!("mqtt_publish_timeout");
                    return Err("publish_timeout");
                }
            }
        }
    }
}
