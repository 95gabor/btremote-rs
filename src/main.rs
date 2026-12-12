//! btremote-rs: BLE HID (HOGP) peripheral that wakes an Android TV box, built on
//! the `bluetooth-host` crate (raw HCI user channel, NO BlueZ). Unlike the BlueZ
//! version, this stack persists the bonded client's CCCD subscription to disk and
//! restores it on reconnect, so wake survives a process restart / reboot WITHOUT
//! re-pairing.
//!
//! HTTP control on :8723 (same API as the Go/BlueZ version, so HA is unchanged):
//!   GET /send?type=consumer&code=power   -> the wake/toggle (press+release)
//!   GET /status                          -> JSON state
//!   GET /                                -> live passkey page (read on a phone while pairing)

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bluetooth_host::adv::Uuid;
use bluetooth_host::gatt::server::{Access, CharacteristicDef, DescriptorDef, ServiceDef};
use bluetooth_host::smp::{Agent, BoxFuture, OobData};
use bluetooth_host::{
    Address, AdvertisingParams, Host, HostConfig, HostEvent, IoCapability, Method, TransportSpec,
};

const DEVICE_NAME: &str = "HA TV Remote";
const APPEARANCE: u16 = 0x0180; // Generic Remote Control
const HTTP_ADDR: &str = "0.0.0.0:8723";
const DATA_DIR: &str = "/opt/btremote-rs/data";

// HID report descriptor: keyboard(id 1) + consumer(id 2) + system(id 3).
// Byte-for-byte identical to the working BlueZ/Go version.
const REPORT_MAP: &[u8] = &[
    0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x85, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00,
    0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x95, 0x01, 0x75, 0x08, 0x81, 0x01, 0x95, 0x06,
    0x75, 0x08, 0x15, 0x00, 0x25, 0x65, 0x05, 0x07, 0x19, 0x00, 0x29, 0x65, 0x81, 0x00, 0xC0, 0x05,
    0x0C, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x02, 0x15, 0x00, 0x26, 0xFF, 0x03, 0x19, 0x00, 0x2A, 0xFF,
    0x03, 0x75, 0x10, 0x95, 0x01, 0x81, 0x00, 0xC0, 0x05, 0x01, 0x09, 0x80, 0xA1, 0x01, 0x85, 0x03,
    0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x03, 0x09, 0x81, 0x09, 0x82, 0x09, 0x83, 0x81, 0x02,
    0x95, 0x05, 0x75, 0x01, 0x81, 0x01, 0xC0,
];

fn consumer_usage(code: &str) -> Option<u16> {
    Some(match code {
        "power" => 0x0030,
        "home" => 0x0223,
        "menu" => 0x0040,
        "playpause" => 0x00CD,
        "ok" => 0x0041,
        "back" => 0x0224,
        "volup" => 0x00E9,
        "voldown" => 0x00EA,
        _ => return code.parse::<u16>().ok().or_else(|| u16::from_str_radix(code.trim_start_matches("0x"), 16).ok()),
    })
}
fn keyboard_code(code: &str) -> Option<u8> {
    Some(match code {
        "kbpower" => 0x66,
        "enter" => 0x28,
        "esc" => 0x29,
        "home" => 0x4A,
        "up" => 0x52,
        "down" => 0x51,
        "left" => 0x50,
        "right" => 0x4F,
        _ => return code.parse::<u8>().ok(),
    })
}
fn system_bit(code: &str) -> Option<u8> {
    Some(match code {
        "powerdown" => 0,
        "sleep" => 1,
        "wake" => 2,
        _ => return None,
    })
}

#[derive(Default)]
struct State {
    passkey: Option<u32>,
    displaying: bool,
    peer: Option<Address>,
    connected: HashMap<u16, Address>, // conn handle -> peer
    paired: bool,
    // value handle -> (notify, indicate) as last reported
    subs: HashMap<u16, (bool, bool)>,
    keyboard_h: u16,
    consumer_h: u16,
    system_h: u16,
    controller_addr: String,
}

type Shared = Arc<Mutex<State>>;

// ----- pairing agent: capture the displayed passkey for the live web page -----
struct WebAgent(Shared);
impl Agent for WebAgent {
    fn accept(&self, _peer: Address, _m: Method) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
    fn display_passkey(&self, peer: Address, passkey: u32) -> BoxFuture<'_, ()> {
        let st = self.0.clone();
        Box::pin(async move {
            {
                let mut s = st.lock().unwrap();
                s.passkey = Some(passkey);
                s.displaying = true;
                s.peer = Some(peer);
            }
            tracing::warn!(">>> ENTER THIS ON THE TV: {passkey:06} <<<  (peer {peer})");
        })
    }
    fn request_passkey(&self, _peer: Address) -> BoxFuture<'_, Option<u32>> {
        Box::pin(async { None })
    }
    fn confirm_number(&self, _peer: Address, _n: u32) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }
    fn oob_data(&self, _peer: Address) -> BoxFuture<'_, Option<OobData>> {
        Box::pin(async { None })
    }
}

fn u16uuid(v: u16) -> Uuid {
    Uuid::Uuid16(v)
}

fn chr(
    uuid: u16,
    props: &[&str],
    value: Vec<u8>,
    read: Access,
    write: Access,
    descriptors: Vec<DescriptorDef>,
) -> CharacteristicDef {
    CharacteristicDef {
        uuid: u16uuid(uuid),
        properties: props.iter().map(|s| s.to_string()).collect(),
        read,
        write,
        value,
        max_len: 512,
        description: None,
        descriptors,
    }
}

fn report_ref(report_id: u8) -> DescriptorDef {
    DescriptorDef {
        uuid: u16uuid(0x2908),
        read: Access::Encrypted,
        write: Access::Never,
        value: vec![report_id, 0x01], // 0x01 = Input report
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .init();

    std::fs::create_dir_all(DATA_DIR).ok();
    let st: Shared = Arc::new(Mutex::new(State::default()));

    let use_public = std::env::var("USE_PUBLIC_ADDR").ok().as_deref() == Some("1");
    let cfg = HostConfig {
        data_dir: Some(PathBuf::from(DATA_DIR)),
        device_name: DEVICE_NAME.to_string(),
        appearance: APPEARANCE,
        io_capability: IoCapability::DisplayOnly,
        agent: Arc::new(WebAgent(st.clone())),
        bonding: true,
        mitm: true,
        secure_connections_only: false,
        use_public_address: use_public, // default: stable static random address in data_dir
        ..HostConfig::default()
    };

    let spec: TransportSpec = "hci0".parse().expect("transport spec");
    let host = Host::open(&spec, cfg).await.expect("open hci0 (user channel)");
    let addr = host.address();
    tracing::warn!("controller/identity address = {addr}  (use_public_address={use_public})");
    st.lock().unwrap().controller_addr = addr.to_string();

    // ----- GATT services (GAP + GATT + Service Changed are added by the stack) -----
    let server = host.gatt_server();

    // Device Information (0x180A): PnP ID
    server
        .add(&ServiceDef {
            uuid: u16uuid(0x180A),
            primary: true,
            characteristics: vec![chr(
                0x2A50,
                &["read"],
                vec![0x02, 0x6B, 0x1D, 0x46, 0x02, 0x01, 0x00],
                Access::Open,
                Access::Never,
                vec![],
            )],
        })
        .await
        .expect("add DIS");

    // Battery (0x180F)
    server
        .add(&ServiceDef {
            uuid: u16uuid(0x180F),
            primary: true,
            characteristics: vec![chr(
                0x2A19,
                &["read", "notify"],
                vec![100],
                Access::Open,
                Access::Never,
                vec![],
            )],
        })
        .await
        .expect("add battery");

    // HID (0x1812)
    let hid = server
        .add(&ServiceDef {
            uuid: u16uuid(0x1812),
            primary: true,
            characteristics: vec![
                // HID Information
                chr(0x2A4A, &["read"], vec![0x11, 0x01, 0x00, 0x03], Access::Open, Access::Never, vec![]),
                // Report Map
                chr(0x2A4B, &["read"], REPORT_MAP.to_vec(), Access::Encrypted, Access::Never, vec![]),
                // HID Control Point
                chr(0x2A4C, &["write_without_response"], vec![0], Access::Open, Access::Open, vec![]),
                // Protocol Mode
                chr(0x2A4E, &["read", "write_without_response"], vec![0x01], Access::Open, Access::Open, vec![]),
                // Report: keyboard (id 1, 8 bytes)
                chr(0x2A4D, &["read", "notify"], vec![0u8; 8], Access::Encrypted, Access::Never, vec![report_ref(1)]),
                // Report: consumer (id 2, 2 bytes)  <-- the wake char
                chr(0x2A4D, &["read", "notify"], vec![0u8; 2], Access::Encrypted, Access::Never, vec![report_ref(2)]),
                // Report: system (id 3, 1 byte)
                chr(0x2A4D, &["read", "notify"], vec![0u8; 1], Access::Encrypted, Access::Never, vec![report_ref(3)]),
            ],
        })
        .await
        .expect("add HID");

    // characteristics are returned in the order given; indices 4,5,6 are the reports
    {
        let mut s = st.lock().unwrap();
        s.keyboard_h = hid.characteristics[4].1;
        s.consumer_h = hid.characteristics[5].1;
        s.system_h = hid.characteristics[6].1;
        tracing::warn!(
            "report handles: keyboard={} consumer={} system={}",
            s.keyboard_h, s.consumer_h, s.system_h
        );
    }

    start_advertising(&host).await;

    // HTTP control endpoint
    tokio::spawn(serve_http(st.clone(), host.clone()));

    // Event loop
    let mut events = host.events();
    loop {
        match events.recv().await {
            Ok(ev) => handle_event(ev, &st, &host).await,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!("event lag: dropped {n}");
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                tracing::error!("event channel closed; exiting");
                break;
            }
        }
    }
}

async fn start_advertising(host: &Host) {
    let params = AdvertisingParams {
        connectable: true,
        scannable: true,
        legacy: Some(true),
        interval_min_ms: 30,
        interval_max_ms: 60,
        ..AdvertisingParams::default()
    };
    // AD: Flags (LE General Disc + BR/EDR not supported), 16-bit service UUID 0x1812, appearance
    let adv_data: Vec<u8> = [
        &[0x02u8, 0x01, 0x06][..],
        &[0x03, 0x03, 0x12, 0x18][..],
        &[0x03, 0x19, (APPEARANCE & 0xff) as u8, (APPEARANCE >> 8) as u8][..],
    ]
    .concat();
    // Scan response: complete local name
    let name = DEVICE_NAME.as_bytes();
    let mut sr = vec![(name.len() + 1) as u8, 0x09];
    sr.extend_from_slice(name);

    match host.advertise(&params, &adv_data, &sr).await {
        Ok(_) => tracing::warn!("advertising as {DEVICE_NAME:?} (connectable)"),
        Err(e) => tracing::error!("advertise failed: {e}"),
    }
}

async fn handle_event(ev: HostEvent, st: &Shared, host: &Host) {
    match ev {
        HostEvent::Connected(c) => {
            let h = c.handle();
            let peer = c.peer();
            let id = c.identity();
            tracing::warn!("connected: handle={h} peer={peer} id={id} role={:?}", c.role());
            let mut s = st.lock().unwrap();
            s.connected.insert(h, peer);
            // Mirror the restored subscription (the stack restores bond.cccd on
            // connect) into our view so /status is accurate after a reconnect.
            if let Some(bond) = host.keys().bond(&id) {
                s.paired = true;
                for (vh, bits) in bond.cccd {
                    s.subs.insert(vh, (bits & 1 != 0, bits & 2 != 0));
                }
            }
        }
        HostEvent::Disconnected { handle, peer, reason } => {
            tracing::warn!("disconnected: handle={handle} peer={peer} reason=0x{reason:02x}");
            {
                let mut s = st.lock().unwrap();
                s.connected.remove(&handle);
                s.subs.clear();
            }
            // Re-advertise so the bonded TV can reconnect.
            start_advertising(host).await;
        }
        HostEvent::Paired { handle, identity, bonded, security } => {
            tracing::warn!(
                "PAIRED: handle={handle} identity={identity} bonded={bonded} enc={} auth={} sc={}",
                security.encrypted, security.authenticated, security.secure_connections
            );
            let mut s = st.lock().unwrap();
            s.paired = true;
            s.displaying = false;
            s.passkey = None;
        }
        HostEvent::PairingFailed { handle, reason } => {
            tracing::error!("pairing FAILED: handle={handle} reason={reason}");
            let mut s = st.lock().unwrap();
            s.displaying = false;
            s.passkey = None;
        }
        HostEvent::GattSubscription { handle, attribute, notify, indicate } => {
            tracing::warn!("subscription: conn={handle} attr={attribute} notify={notify} indicate={indicate}");
            st.lock().unwrap().subs.insert(attribute, (notify, indicate));
            // Persist the subscription to the bond IMMEDIATELY (not just on
            // disconnect) so a crash / reboot keeps it: this is what lets wake
            // survive a restart without re-pairing.
            persist_cccd(st, host, handle);
        }
        HostEvent::GattWrite { handle, attribute, value } => {
            tracing::info!("gatt write: conn={handle} attr={attribute} value={value:02x?}");
        }
        HostEvent::Stopped(e) => {
            tracing::error!("host stopped: {e}");
        }
        _ => {}
    }
}

// Persist the current subscription set into the connected peer's bond, so it
// survives a process restart / reboot (the stack otherwise only writes it on a
// clean disconnect, which a kill/reboot skips).
fn persist_cccd(st: &Shared, host: &Host, conn_handle: u16) {
    let cccd: Vec<(u16, u16)> = {
        let s = st.lock().unwrap();
        s.subs
            .iter()
            .filter_map(|(h, (n, i))| {
                let bits = (*n as u16) | ((*i as u16) << 1);
                (bits != 0).then_some((*h, bits))
            })
            .collect()
    };
    if let Some(c) = host.connection(conn_handle) {
        let id = c.identity();
        match host.keys().update(&id, |b| b.cccd = cccd.clone()) {
            Ok(true) => tracing::warn!("persisted cccd {cccd:?} for {id}"),
            Ok(false) => tracing::warn!("no bond for {id} yet; cccd not persisted"),
            Err(e) => tracing::error!("persist cccd for {id}: {e}"),
        }
    }
}

// ----- send a HID report (press then release) -----
async fn send(host: &Host, st: &Shared, kind: &str, code: &str) -> Result<usize, String> {
    let (handle, press, release): (u16, Vec<u8>, Vec<u8>) = {
        let s = st.lock().unwrap();
        match kind {
            "consumer" => {
                let u = consumer_usage(code).ok_or("bad consumer code")?;
                (s.consumer_h, vec![(u & 0xff) as u8, (u >> 8) as u8], vec![0, 0])
            }
            "keyboard" => {
                let kc = keyboard_code(code).ok_or("bad keyboard code")?;
                (s.keyboard_h, vec![0, 0, kc, 0, 0, 0, 0, 0], vec![0, 0, 0, 0, 0, 0, 0, 0])
            }
            "system" => {
                let b = system_bit(code).ok_or("bad system code")?;
                (s.system_h, vec![1u8 << b], vec![0])
            }
            _ => return Err("bad type".into()),
        }
    };
    let server = host.gatt_server();
    let n = server.notify(handle, &press).await.map_err(|e| e.to_string())?;
    tokio::time::sleep(Duration::from_millis(60)).await;
    let _ = server.notify(handle, &release).await;
    tracing::warn!("sent {kind}/{code} -> {n} subscriber(s)");
    Ok(n)
}

// ----- minimal hand-rolled HTTP/1.1 (GET only), no framework -----
async fn serve_http(st: Shared, host: Host) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = match tokio::net::TcpListener::bind(HTTP_ADDR).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("http bind {HTTP_ADDR}: {e}");
            return;
        }
    };
    tracing::warn!("http on {HTTP_ADDR}");
    loop {
        let (mut sock, _) = match listener.accept().await {
            Ok(x) => x,
            Err(_) => continue,
        };
        let st = st.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
            let (route, query) = match path.split_once('?') {
                Some((r, q)) => (r, q),
                None => (path, ""),
            };
            let get = |key: &str| -> Option<String> {
                query.split('&').find_map(|kv| {
                    let (k, v) = kv.split_once('=')?;
                    (k == key).then(|| v.to_string())
                })
            };

            let (status, ctype, body) = match route {
                "/send" => {
                    let kind = get("type").unwrap_or_else(|| "consumer".into());
                    let code = get("code").unwrap_or_else(|| "power".into());
                    match send(&host, &st, &kind, &code).await {
                        Ok(n) => ("200 OK", "application/json", format!("{{\"ok\":true,\"subscribers\":{n}}}")),
                        Err(e) => ("400 Bad Request", "application/json", format!("{{\"ok\":false,\"error\":\"{e}\"}}")),
                    }
                }
                "/status" => {
                    let s = st.lock().unwrap();
                    let consumer_sub = s.subs.get(&s.consumer_h).map(|x| x.0).unwrap_or(false);
                    let devs: Vec<String> = s
                        .connected
                        .iter()
                        .map(|(h, p)| {
                            let (enc, bonded) = host
                                .connection(*h)
                                .map(|c| {
                                    let sec = c.security();
                                    (sec.encrypted, sec.bonded)
                                })
                                .unwrap_or((false, false));
                            format!("{{\"handle\":{h},\"peer\":\"{p}\",\"encrypted\":{enc},\"bonded\":{bonded}}}")
                        })
                        .collect();
                    let bonds_known = host.keys().bonds().len();
                    let body = format!(
                        "{{\"ok\":true,\"controller\":\"{}\",\"paired\":{},\"displaying\":{},\"connected\":[{}],\"consumer_subscribed\":{},\"bonds_stored\":{}}}",
                        s.controller_addr, s.paired, s.displaying, devs.join(","), consumer_sub, bonds_known
                    );
                    ("200 OK", "application/json", body)
                }
                "/" => {
                    let s = st.lock().unwrap();
                    let pk = s.passkey.map(|p| format!("{p:06}")).unwrap_or_else(|| "— nincs aktív párosítás —".into());
                    let body = format!(
                        "<!doctype html><meta charset=utf-8><meta http-equiv=refresh content=1>\
                         <meta name=viewport content=\"width=device-width,initial-scale=1\">\
                         <body style=\"font-family:sans-serif;text-align:center;background:#111;color:#eee\">\
                         <h2>HA TV Remote — párosítási kód</h2>\
                         <div style=\"font-size:72px;letter-spacing:8px;margin:24px\">{pk}</div>\
                         <p>Írd be ezt a TV‑n (frissül magától).</p></body>"
                    );
                    ("200 OK", "text/html; charset=utf-8", body)
                }
                _ => ("404 Not Found", "text/plain", "not found".into()),
            };

            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n{body}",
                body.as_bytes().len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
    }
}
