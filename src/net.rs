//! Network tab: connection (interface, IP, gateway, DNS, Wi-Fi), reachability checks (ping,
//! DNS lookups) and TCP listening ports. Everything is read-only and collected on a
//! background thread when the tab is opened or `r` is pressed; each step fills the shared
//! state as soon as it is done, so the fast parts show while ping / Wi-Fi are still running.

use std::collections::{HashMap, HashSet};
use std::net::ToSocketAddrs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::util;

/// Host pinged besides the gateway: a public anycast resolver, reachable almost everywhere.
pub const PUBLIC_HOST: &str = "1.1.1.1";
/// Names resolved to time DNS.
const DNS_NAMES: &[&str] = &["apple.com", "google.com"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ping {
    pub label: String,
    pub host: String,
    pub sent: u32,
    pub recv: u32,
    pub avg_ms: Option<f64>,
    pub err: Option<String>,
    pub done: bool,
}

impl Ping {
    pub fn loss_pct(&self) -> Option<f64> {
        (self.sent > 0)
            .then(|| 100.0 * (self.sent - self.recv.min(self.sent)) as f64 / self.sent as f64)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DnsTest {
    pub name: String,
    pub ms: Option<f64>,
    pub err: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listen {
    pub pid: u32,
    pub uid: u32,
    pub user: String,
    pub cmd: String,
    /// `*:7000`, `127.0.0.1:62174`, `[::1]:8080`
    pub addrs: Vec<String>,
    pub port: u16,
}

impl Listen {
    /// Bound to every interface (reachable from the network, firewall permitting).
    pub fn public(&self) -> bool {
        self.addrs
            .iter()
            .any(|a| a.starts_with("*:") || a.starts_with("0.0.0.0:") || a.starts_with("[::]:"))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wifi {
    pub status: String,
    pub ssid: String,
    pub channel: String,
    pub phy: String,
    pub rate: String,
    pub signal: Option<i32>,
    pub noise: Option<i32>,
    pub security: String,
}

impl Wifi {
    /// Signal-to-noise ratio in dB: > 25 good, 15-25 fair, < 15 poor.
    pub fn snr(&self) -> Option<i32> {
        Some(self.signal? - self.noise?)
    }
}

#[derive(Clone, Debug, Default)]
pub struct NetState {
    pub iface: String,
    /// "Wi-Fi", "Ethernet", "Thunderbolt Bridge"...
    pub port_name: String,
    pub ip: String,
    pub gateway: String,
    pub dns: Vec<String>,
    /// None while loading (or no Wi-Fi interface)
    pub wifi: Option<Wifi>,
    pub wifi_done: bool,
    pub pings: Vec<Ping>,
    pub dns_tests: Vec<DnsTest>,
    pub dns_done: bool,
    pub ports: Vec<Listen>,
    pub ports_done: bool,
    pub updated: Option<Instant>,
}

// ------------------------------------------------------------------ parsers

/// `route -n get default` -> (gateway, interface)
pub fn parse_route(out: &str) -> (String, String) {
    let mut gw = String::new();
    let mut ifc = String::new();
    for l in out.lines() {
        if let Some((k, v)) = l.trim().split_once(':') {
            match k.trim() {
                "gateway" => gw = v.trim().to_string(),
                "interface" => ifc = v.trim().to_string(),
                _ => {}
            }
        }
    }
    (gw, ifc)
}

/// `scutil --dns` -> unique nameservers, in order.
pub fn parse_scutil_dns(out: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    out.lines()
        .filter_map(|l| {
            let l = l.trim();
            l.starts_with("nameserver[")
                .then(|| l.split_once(':').map(|(_, v)| v.trim().to_string()))
                .flatten()
        })
        .filter(|s| seen.insert(s.clone()))
        .collect()
}

/// `networksetup -listallhardwareports` -> device -> port name ("en0" -> "Wi-Fi").
pub fn parse_hw_ports(out: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    let mut name = None;
    for l in out.lines() {
        if let Some(n) = l.strip_prefix("Hardware Port: ") {
            name = Some(n.trim().to_string());
        } else if let Some(d) = l.strip_prefix("Device: ")
            && let Some(n) = name.take()
        {
            m.insert(d.trim().to_string(), n);
        }
    }
    m
}

/// `ping -c N -q` summary -> (sent, received, avg ms).
pub fn parse_ping(out: &str) -> Option<(u32, u32, Option<f64>)> {
    let mut res = None;
    let mut avg = None;
    for l in out.lines() {
        if l.contains("packets transmitted") {
            let nums: Vec<u32> = l
                .split(',')
                .filter_map(|p| p.split_whitespace().next()?.parse().ok())
                .collect();
            if nums.len() >= 2 {
                res = Some((nums[0], nums[1]));
            }
        } else if l.starts_with("round-trip") || l.starts_with("rtt") {
            // round-trip min/avg/max/stddev = 8.443/8.919/9.599/0.493 ms
            avg = l
                .split('=')
                .nth(1)
                .and_then(|v| v.trim().split('/').nth(1))
                .and_then(|a| a.parse().ok());
        }
    }
    res.map(|(s, r)| (s, r, avg))
}

/// `lsof -nP -iTCP -sTCP:LISTEN -FpcLun` -> one entry per process and port.
/// Field lines: p<pid> c<command> u<uid> L<login> f<fd> n<name>.
pub fn parse_lsof(out: &str) -> Vec<Listen> {
    let mut v: Vec<Listen> = Vec::new();
    let (mut pid, mut uid, mut cmd, mut user) = (0u32, 0u32, String::new(), String::new());
    for l in out.lines() {
        let (tag, val) = match l.chars().next() {
            Some(c) => (c, &l[c.len_utf8()..]),
            None => continue,
        };
        match tag {
            'p' => pid = val.parse().unwrap_or(0),
            'c' => cmd = val.to_string(),
            'u' => uid = val.parse().unwrap_or(0),
            'L' => user = val.to_string(),
            'n' => {
                let addr = val.split_whitespace().next().unwrap_or(val).to_string();
                let Some(port) = addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) else {
                    continue;
                };
                match v.iter_mut().find(|x| x.pid == pid && x.port == port) {
                    Some(x) => {
                        if !x.addrs.contains(&addr) {
                            x.addrs.push(addr);
                        }
                    }
                    None => v.push(Listen {
                        pid,
                        uid,
                        user: user.clone(),
                        cmd: cmd.clone(),
                        addrs: vec![addr],
                        port,
                    }),
                }
            }
            _ => {}
        }
    }
    v.sort_by_key(|l| (!l.public(), l.port, l.pid));
    v
}

/// `system_profiler SPAirPortDataType -xml` (a plist) -> the connected (or first) Wi-Fi
/// interface. Path: `[0]._items[*].spairport_airport_interfaces[*]`.
pub fn parse_airport(xml: &[u8]) -> Option<Wifi> {
    let v = plist::Value::from_reader_xml(xml).ok()?;
    let ifaces: Vec<&plist::Dictionary> = v
        .as_array()?
        .iter()
        .filter_map(|r| r.as_dictionary()?.get("_items")?.as_array())
        .flatten()
        .filter_map(|it| {
            it.as_dictionary()?
                .get("spairport_airport_interfaces")?
                .as_array()
        })
        .flatten()
        .filter_map(|i| i.as_dictionary())
        .collect();
    let text = |d: Option<&plist::Dictionary>, k: &str| -> String {
        match d.and_then(|d| d.get(k)) {
            Some(plist::Value::String(s)) => s.clone(),
            Some(plist::Value::Integer(i)) => i.to_string(),
            Some(plist::Value::Real(r)) => r.to_string(),
            _ => String::new(),
        }
    };
    let mut best: Option<Wifi> = None;
    for i in ifaces {
        let status = text(Some(i), "spairport_status_information");
        let Some(st) = status.strip_prefix("spairport_status_") else {
            continue; // awdl0 and other non-Wi-Fi entries
        };
        let cur = i
            .get("spairport_current_network_information")
            .and_then(|c| c.as_dictionary());
        // "-47 dBm / -93 dBm"
        let sn = text(cur, "spairport_signal_noise");
        let mut it = sn
            .split('/')
            .map(|p| p.trim().trim_end_matches("dBm").trim().parse::<i32>().ok());
        let (signal, noise) = (it.next().flatten(), it.next().flatten());
        let w = Wifi {
            status: st.replace('_', " "),
            ssid: text(cur, "_name"),
            channel: text(cur, "spairport_network_channel"),
            phy: text(cur, "spairport_network_phymode"),
            rate: text(cur, "spairport_network_rate"),
            signal,
            noise,
            security: text(cur, "spairport_security_mode")
                .trim_start_matches("spairport_security_mode_")
                .replace('_', " "),
        };
        let connected = st == "connected";
        if connected || best.is_none() {
            best = Some(w);
            if connected {
                break;
            }
        }
    }
    best
}

// ------------------------------------------------------------------ collection

fn ping(host: &str, label: &str) -> Ping {
    let out = util::output(&["/sbin/ping", "-c", "4", "-q", "-i", "0.3", "-t", "5", host]);
    let mut p = Ping {
        label: label.into(),
        host: host.into(),
        done: true,
        ..Default::default()
    };
    match out.as_deref().and_then(parse_ping) {
        Some((s, r, avg)) => {
            p.sent = s;
            p.recv = r;
            p.avg_ms = avg;
        }
        None => p.err = Some("ping failed".into()),
    }
    p
}

fn dns_test(name: &str) -> DnsTest {
    let t = Instant::now();
    match (name, 443)
        .to_socket_addrs()
        .map(|mut a| a.next().is_some())
    {
        Ok(true) => DnsTest {
            name: name.into(),
            ms: Some(t.elapsed().as_secs_f64() * 1000.0),
            err: None,
        },
        Ok(false) => DnsTest {
            name: name.into(),
            ms: None,
            err: Some("no address".into()),
        },
        Err(e) => DnsTest {
            name: name.into(),
            ms: None,
            err: Some(util::oneline(&e.to_string())),
        },
    }
}

pub fn ports() -> Vec<Listen> {
    parse_lsof(
        &util::output(&["/usr/sbin/lsof", "-nP", "-iTCP", "-sTCP:LISTEN", "-FpcLun"])
            .unwrap_or_default(),
    )
}

/// Refresh everything in the background; no-op while a refresh is running.
pub fn refresh(state: Arc<Mutex<NetState>>, busy: Arc<AtomicBool>) {
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let _done = util::ClearOnDrop(busy);
        let set = |f: &dyn Fn(&mut NetState)| f(&mut state.lock().unwrap());
        let (gw, ifc) = parse_route(
            &util::output(&["/sbin/route", "-n", "get", "default"]).unwrap_or_default(),
        );
        let ip = if ifc.is_empty() {
            String::new()
        } else {
            util::output(&["/usr/sbin/ipconfig", "getifaddr", &ifc])
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let port_name = parse_hw_ports(
            &util::output(&["/usr/sbin/networksetup", "-listallhardwareports"]).unwrap_or_default(),
        )
        .remove(&ifc)
        .unwrap_or_default();
        let dns =
            parse_scutil_dns(&util::output(&["/usr/sbin/scutil", "--dns"]).unwrap_or_default());
        let mut targets: Vec<(String, String)> = Vec::new();
        if !gw.is_empty() {
            targets.push((gw.clone(), "gateway".into()));
        }
        targets.push((PUBLIC_HOST.into(), "internet".into()));
        set(&|s| {
            s.iface = ifc.clone();
            s.port_name = port_name.clone();
            s.ip = ip.clone();
            s.gateway = gw.clone();
            s.dns = dns.clone();
            s.pings = targets
                .iter()
                .map(|(h, l)| Ping {
                    label: l.clone(),
                    host: h.clone(),
                    ..Default::default()
                })
                .collect();
            s.dns_tests.clear();
            s.dns_done = false;
            s.wifi_done = false;
            s.ports_done = false;
        });
        let p = ports();
        set(&|s| {
            s.ports = p.clone();
            s.ports_done = true;
        });
        std::thread::scope(|sc| {
            for (i, (h, l)) in targets.iter().enumerate() {
                let set = &set;
                sc.spawn(move || {
                    let r = ping(h, l);
                    set(&|s| {
                        if let Some(p) = s.pings.get_mut(i) {
                            *p = r.clone();
                        }
                    });
                });
            }
            let d: Vec<DnsTest> = DNS_NAMES.iter().map(|n| dns_test(n)).collect();
            set(&|s| {
                s.dns_tests = d.clone();
                s.dns_done = true;
            });
        });
        // Wi-Fi details last: system_profiler makes the card scan for networks, which
        // stalls traffic for a moment and would show up as ping loss / latency above.
        let w = util::output(&["/usr/sbin/system_profiler", "SPAirPortDataType", "-xml"])
            .and_then(|x| parse_airport(x.as_bytes()));
        set(&|s| {
            s.wifi = w.clone();
            s.wifi_done = true;
        });
        set(&|s| s.updated = Some(Instant::now()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_dns_hw() {
        let r = "   route to: default\ndestination: default\n    gateway: 192.168.1.1\n  interface: en0\n";
        assert_eq!(parse_route(r), ("192.168.1.1".into(), "en0".into()));
        let d = "resolver #1\n  nameserver[0] : 1.1.1.1\n  nameserver[1] : 8.8.8.8\nresolver #2\n  nameserver[0] : 1.1.1.1\n";
        assert_eq!(parse_scutil_dns(d), ["1.1.1.1", "8.8.8.8"]);
        let hw = "\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: aa\n\nHardware Port: Thunderbolt Bridge\nDevice: bridge0\n";
        let m = parse_hw_ports(hw);
        assert_eq!(m["en0"], "Wi-Fi");
        assert_eq!(m["bridge0"], "Thunderbolt Bridge");
    }

    #[test]
    fn ping_summary() {
        let ok = "--- 1.1.1.1 ping statistics ---\n4 packets transmitted, 3 packets received, 25.0% packet loss\nround-trip min/avg/max/stddev = 8.443/8.919/9.599/0.493 ms\n";
        assert_eq!(parse_ping(ok), Some((4, 3, Some(8.919))));
        let lost = "4 packets transmitted, 0 packets received, 100.0% packet loss\n";
        assert_eq!(parse_ping(lost), Some((4, 0, None)));
        assert_eq!(parse_ping("ping: cannot resolve x"), None);
        let p = Ping {
            sent: 4,
            recv: 3,
            ..Default::default()
        };
        assert_eq!(p.loss_pct(), Some(25.0));
    }

    #[test]
    fn lsof_fields() {
        let out = "p992\ncrapportd\nu501\nLme\nf12\nn*:56352\nf13\nn*:56352\np15340\nclimactl\nu501\nLme\nf13\nn127.0.0.1:62174\np77\ncnode\nu501\nLme\nf20\nn[::1]:3000\nf21\nn127.0.0.1:3000\n";
        let v = parse_lsof(out);
        assert_eq!(v.len(), 3);
        // public first
        assert_eq!(v[0].cmd, "rapportd");
        assert!(v[0].public());
        assert_eq!(v[0].addrs, ["*:56352"]); // IPv4 + IPv6 deduped
        let node = v.iter().find(|l| l.cmd == "node").unwrap();
        assert_eq!(node.port, 3000);
        assert_eq!(node.addrs.len(), 2);
        assert!(!node.public());
        assert_eq!(node.uid, 501);
    }

    #[test]
    fn airport_plist() {
        let x = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array><dict><key>_items</key><array><dict>
<key>spairport_airport_interfaces</key><array>
 <dict><key>_name</key><string>en0</string>
  <key>spairport_status_information</key><string>spairport_status_connected</string>
  <key>spairport_current_network_information</key><dict>
   <key>_name</key><string>&lt;redacted&gt;</string>
   <key>spairport_network_channel</key><string>161 (5GHz, 40MHz)</string>
   <key>spairport_network_phymode</key><string>802.11n</string>
   <key>spairport_network_rate</key><integer>300</integer>
   <key>spairport_security_mode</key><string>spairport_security_mode_wpa2_personal</string>
   <key>spairport_signal_noise</key><string>-47 dBm / -93 dBm</string>
  </dict></dict>
 <dict><key>_name</key><string>awdl0</string></dict>
</array></dict></array></dict></array></plist>"#;
        let w = parse_airport(x.as_bytes()).unwrap();
        assert_eq!(w.status, "connected");
        assert_eq!(w.ssid, "<redacted>");
        assert_eq!(w.channel, "161 (5GHz, 40MHz)");
        assert_eq!(w.rate, "300");
        assert_eq!(
            (w.signal, w.noise, w.snr()),
            (Some(-47), Some(-93), Some(46))
        );
        assert_eq!(w.security, "wpa2 personal");
        assert!(parse_airport(b"not a plist").is_none());
    }
}
